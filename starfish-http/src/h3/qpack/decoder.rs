//! QPACK decoder (RFC 9204).
//!
//! Uses stateless decoding via the pure-Rust `qpack` crate.  Dynamic-table
//! capacity is advertised as zero, so no decoder-stream instructions are
//! produced and no encoder-stream data is expected.

use crate::h3::H3HeaderFields;

use bytes::Bytes;
use qpack::{decode_stateless, DecoderError};

use crate::error::HttpError;
use crate::h3::LOCAL_MAX_FIELD_SECTION_SIZE;

/// QPACK decoder.
pub struct QpackDecoder {
    /// Maximum dynamic table capacity.
    max_table_capacity: usize,
    _blocked_streams: usize,
    pending_stream_data: Vec<u8>,
}

impl QpackDecoder {
    /// Create a new decoder with no dynamic table.
    pub fn new() -> Self {
        Self::with_capacity(0, 0)
    }

    /// Create a decoder with the given dynamic-table capacity and blocked-stream limit.
    ///
    /// In stateless mode the capacity and blocked-stream values are stored but
    /// do not affect decoding — only the static table is used.
    pub fn with_capacity(capacity: usize, blocked_streams: usize) -> Self {
        Self {
            max_table_capacity: capacity,
            _blocked_streams: blocked_streams,
            pending_stream_data: Vec::new(),
        }
    }

    /// Get the max dynamic table capacity.
    pub fn max_table_capacity(&self) -> usize {
        self.max_table_capacity
    }

    /// Feed encoder-stream data from the peer.
    ///
    /// The peer may open this stream, but our zero-capacity SETTINGS forbid
    /// sending even a Set Dynamic Table Capacity instruction (RFC 9204 §3.2.3).
    pub fn feed_encoder_stream(&mut self, data: &[u8]) -> Result<(), HttpError> {
        if data.is_empty() {
            Ok(())
        } else {
            Err(HttpError::Qpack(
                "encoder instruction received in stateless mode".into(),
            ))
        }
    }

    /// Decode a QPACK header block into a list of `(name, value)` pairs.
    ///
    /// Returns `Ok(None)` when the block is temporarily blocked on dynamic-table
    /// state and must be retried after more encoder-stream data arrives.
    /// In stateless mode this never happens — blocks always decode immediately.
    pub fn decode_header_block(
        &mut self,
        _stream_id: u64,
        data: &[u8],
    ) -> Result<Option<H3HeaderFields>, HttpError> {
        // qpack 0.1 skips these prefix checks when table capacity is zero.
        // RFC 9204 §4.5.1 encodes zero required inserts in exactly one octet.
        if let [count, delta, ..] = data {
            if *count != 0 {
                return Err(HttpError::Qpack(
                    "nonzero Required Insert Count with zero table capacity".into(),
                ));
            }
            if delta & 0x80 != 0 {
                return Err(HttpError::Qpack("negative field section Base".into()));
            }
        }
        let mut buf = Bytes::copy_from_slice(data);
        let decoded = decode_stateless(&mut buf, LOCAL_MAX_FIELD_SECTION_SIZE).map_err(
            |error| match error {
                DecoderError::HeaderTooLong(size) => HttpError::H3FieldSectionTooLarge {
                    size,
                    limit: LOCAL_MAX_FIELD_SECTION_SIZE,
                },
                other => HttpError::Qpack(format!("decode header block: {other}")),
            },
        )?;

        let headers = decoded
            .fields
            .into_iter()
            .map(|field| {
                let name = String::from_utf8(field.name.into_owned())
                    .map_err(|_| crate::h3::h3_message_error("invalid HTTP/3 field name"))?;
                Ok((name, Bytes::from(field.value.into_owned())))
            })
            .collect::<Result<_, HttpError>>()?;

        Ok(Some(headers))
    }

    /// Retry a previously-blocked header block after more encoder-stream data arrived.
    ///
    /// In stateless mode there is no blocking, so this always returns `Ok(None)`.
    pub fn try_unblocked(&mut self, _stream_id: u64) -> Result<Option<H3HeaderFields>, HttpError> {
        Ok(None)
    }

    /// Take pending decoder-stream instructions to send to the peer.
    pub fn take_pending_stream_data(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending_stream_data)
    }
}

impl Default for QpackDecoder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h3::qpack::encoder::QpackEncoder;

    #[test]
    fn zero_capacity_allows_open_encoder_stream_but_no_instructions() {
        let mut decoder = QpackDecoder::new();
        decoder.feed_encoder_stream(&[]).unwrap();
        // Insert With Name Reference, Insert Without Name Reference,
        // Set Dynamic Table Capacity (including zero), and Duplicate.
        for prefix in [0x80, 0x40, 0x20, 0x00] {
            assert!(decoder.feed_encoder_stream(&[prefix]).is_err());
        }
    }

    #[test]
    fn stateless_field_section_requires_zero_inserts_and_a_nonnegative_base() {
        let mut decoder = QpackDecoder::new();
        for block in [&[1, 0][..], &[255, 0, 0], &[0, 0x80], &[0, 0xff, 0]] {
            assert!(matches!(
                decoder.decode_header_block(0, block),
                Err(HttpError::Qpack(_))
            ));
        }

        // With no dynamic references, a nonzero Base is valid, including
        // when Delta Base spans more than one byte. 0xd1 indexes :method GET.
        for block in [&[0, 0, 0xd1][..], &[0, 1, 0xd1], &[0, 0x7f, 1, 0xd1]] {
            let fields = decoder.decode_header_block(0, block).unwrap().unwrap();
            assert_eq!(fields, [(":method".to_owned(), Bytes::from_static(b"GET"))]);
        }
    }

    #[test]
    fn decode_static_headers_roundtrip() {
        let mut encoder = QpackEncoder::new();
        let block = encoder
            .encode_header_block(0, &[(":method", "GET"), (":path", "/")])
            .unwrap();

        let mut decoder = QpackDecoder::new();
        let headers = decoder.decode_header_block(0, &block).unwrap().unwrap();
        assert_eq!(headers[0], (":method".into(), "GET".into()));
        assert_eq!(headers[1], (":path".into(), "/".into()));
    }

    #[test]
    fn decode_huffman_literal_headers() {
        let mut encoder = QpackEncoder::new();
        let block = encoder
            .encode_header_block(
                0,
                &[(":authority", "example.com"), ("user-agent", "starfish")],
            )
            .unwrap();

        let mut decoder = QpackDecoder::new();
        let headers = decoder.decode_header_block(0, &block).unwrap().unwrap();

        assert!(headers.contains(&(":authority".into(), "example.com".into())));
        assert!(headers.contains(&("user-agent".into(), "starfish".into())));
    }

    #[test]
    fn decode_dynamic_headers_stateless_fallback() {
        // In stateless mode, apply_peer_settings is a no-op and encoding
        // still works (just without dynamic-table compression).
        let mut encoder = QpackEncoder::new();
        encoder.apply_peer_settings(4096, 8).unwrap();
        let block = encoder
            .encode_header_block(0, &[("x-dynamic", "value")])
            .unwrap();

        let mut decoder = QpackDecoder::with_capacity(4096, 8);
        let headers = decoder.decode_header_block(0, &block).unwrap().unwrap();
        assert!(headers.contains(&("x-dynamic".into(), "value".into())));
    }

    #[test]
    fn decoded_field_section_limit_has_a_typed_policy_error() {
        let value = "x".repeat(LOCAL_MAX_FIELD_SECTION_SIZE as usize);
        let mut encoder = QpackEncoder::new();
        let block = encoder
            .encode_header_block(0, &[("x-large", value.as_str())])
            .unwrap();

        let error = QpackDecoder::new()
            .decode_header_block(0, &block)
            .unwrap_err();
        assert!(matches!(
            error,
            HttpError::H3FieldSectionTooLarge { size, limit }
                if size > limit && limit == LOCAL_MAX_FIELD_SECTION_SIZE
        ));
    }
}
