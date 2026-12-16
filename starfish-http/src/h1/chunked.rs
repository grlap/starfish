//! Chunked transfer-encoding codec (RFC 9112 §7.1).
//!
//! Provides the encode helpers for wrapping data into chunked format and the
//! [`ChunkedDecoder`] for incrementally decoding chunked streams. The decoder
//! shares the parsers' strict CRLF, chunk-extension, trailer validation, and
//! secure default response-body ceiling. A custom ceiling is available through
//! [`ChunkedDecoder::with_max_output_size`]; draining decoded bytes with
//! [`ChunkedDecoder::take_body`] does not restore the per-message budget. This public codec is
//! direction-neutral; request-side users intentionally reuse the response-named
//! default and `RawResponseBodyTooLarge` policy error. Framing has a separate
//! budget of one eighth of the output limit, with a 1 MiB minimum.
//! After an error the decoder cannot consume more input.

use super::{
    strip_chunk_crlf, validate_trailer_line, ChunkFraming, MAX_CHUNK_SIZE_LINE,
    MAX_TRAILER_SECTION_SIZE,
};
use crate::{error::HttpError, DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE};
use std::fmt::Write as FmtWrite;

/// Encode a single chunk in chunked transfer-encoding format.
///
/// Returns the hexadecimal size, CRLF, data, and a final CRLF.
pub fn encode_chunk(data: &[u8]) -> Vec<u8> {
    if data.is_empty() {
        return b"0\r\n\r\n".to_vec();
    }

    let mut buf = String::new();
    let _ = write!(buf, "{:x}\r\n", data.len());
    let mut out = buf.into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\r\n");
    out
}

/// Encode the final (zero-length) chunk.
pub fn encode_last_chunk() -> Vec<u8> {
    b"0\r\n\r\n".to_vec()
}

/// Incremental chunked transfer-encoding decoder.
///
/// Feed raw bytes with [`decode`](Self::decode) and collect decoded body data.
pub struct ChunkedDecoder {
    state: ChunkState,
    buf: Vec<u8>,
    output: Vec<u8>,
    total_output_bytes: usize,
    max_output_size: usize,
    trailer_bytes_read: usize,
    framing: ChunkFraming,
}

#[derive(Debug, PartialEq)]
enum ChunkState {
    Size,
    Data { remaining: usize },
    DataCrlf,
    Trailer,
    Complete,
    Failed,
}

impl ChunkedDecoder {
    pub fn new() -> Self {
        Self::with_max_output_size(DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE)
    }

    /// Create a decoder with a maximum accumulated output size.
    ///
    /// The declared size of each non-empty chunk is charged as soon as its
    /// complete size line arrives, before any of that chunk's payload is
    /// appended to the output buffer. The charge is monotonic for the message
    /// and is not reset by [`Self::take_body`].
    pub fn with_max_output_size(max_output_size: usize) -> Self {
        Self {
            state: ChunkState::Size,
            buf: Vec::new(),
            output: Vec::new(),
            total_output_bytes: 0,
            max_output_size,
            trailer_bytes_read: 0,
            framing: ChunkFraming::new(max_output_size),
        }
    }

    /// Feed bytes and decode. Returns (consumed, complete).
    /// After an error, discard this decoder and retire the connection.
    pub fn decode(&mut self, data: &[u8]) -> Result<(usize, bool), HttpError> {
        if self.state == ChunkState::Failed {
            return Err(HttpError::InvalidChunkEncoding);
        }
        self.parse_input(data)
            .inspect_err(|_| self.state = ChunkState::Failed)
    }

    fn parse_input(&mut self, data: &[u8]) -> Result<(usize, bool), HttpError> {
        let mut pos = 0;
        while pos < data.len() && self.state != ChunkState::Complete {
            match self.state {
                ChunkState::Size => {
                    pos += self.read_size(&data[pos..])?;
                }
                ChunkState::Data { .. } => {
                    pos += self.read_data(&data[pos..]);
                }
                ChunkState::DataCrlf => {
                    pos += self.read_data_crlf(&data[pos..])?;
                }
                ChunkState::Trailer => {
                    pos += self.read_trailer(&data[pos..])?;
                }
                ChunkState::Complete => break,
                ChunkState::Failed => return Err(HttpError::InvalidChunkEncoding),
            }
        }
        Ok((pos, self.state == ChunkState::Complete))
    }

    /// Take the accumulated decoded body data. On failure this can still
    /// contain a prefix. Only `is_complete()` confirms full message framing.
    pub fn take_body(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.output)
    }

    /// Whether decoding is complete.
    pub fn is_complete(&self) -> bool {
        self.state == ChunkState::Complete
    }

    fn read_size(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        for (i, &byte) in data.iter().enumerate() {
            self.buf.push(byte);
            if self.buf.len() > MAX_CHUNK_SIZE_LINE {
                return Err(HttpError::InvalidChunkEncoding);
            }
            if let Some(content) = strip_chunk_crlf(&self.buf)? {
                let size = self.framing.accept(content)?;
                self.buf.clear();
                if size == 0 {
                    self.state = ChunkState::Trailer;
                } else {
                    if size > self.max_output_size.saturating_sub(self.total_output_bytes) {
                        return Err(HttpError::RawResponseBodyTooLarge {
                            limit: self.max_output_size,
                        });
                    }
                    self.total_output_bytes += size;
                    self.state = ChunkState::Data { remaining: size };
                }
                return Ok(i + 1);
            }
        }
        Ok(data.len())
    }

    fn read_data(&mut self, data: &[u8]) -> usize {
        if let ChunkState::Data { remaining } = &mut self.state {
            let take = data.len().min(*remaining);
            self.output.extend_from_slice(&data[..take]);
            *remaining -= take;
            if *remaining == 0 {
                self.state = ChunkState::DataCrlf;
            }
            take
        } else {
            0
        }
    }

    fn read_data_crlf(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        for (i, &byte) in data.iter().enumerate() {
            self.buf.push(byte);
            match self.buf.as_slice() {
                b"\r" => {}
                b"\r\n" => {
                    self.buf.clear();
                    self.state = ChunkState::Size;
                    return Ok(i + 1);
                }
                _ => return Err(HttpError::InvalidChunkEncoding),
            }
        }
        Ok(data.len())
    }

    fn read_trailer(&mut self, data: &[u8]) -> Result<usize, HttpError> {
        for (i, &byte) in data.iter().enumerate() {
            self.buf.push(byte);
            self.trailer_bytes_read += 1;
            if self.trailer_bytes_read > MAX_TRAILER_SECTION_SIZE {
                return Err(HttpError::HeaderTooLarge);
            }
            if let Some(content) = strip_chunk_crlf(&self.buf)? {
                if content.is_empty() {
                    self.buf.clear();
                    self.state = ChunkState::Complete;
                    return Ok(i + 1);
                }
                validate_trailer_line(content)?;
                self.buf.clear();
                return Ok(i + 1);
            }
        }
        Ok(data.len())
    }
}

impl Default for ChunkedDecoder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_single_chunk() {
        let chunk = encode_chunk(b"hello");
        assert_eq!(chunk, b"5\r\nhello\r\n");
    }

    #[test]
    fn encode_empty_is_last() {
        let chunk = encode_chunk(b"");
        assert_eq!(chunk, b"0\r\n\r\n");
    }

    #[test]
    fn decode_single_chunk() {
        let mut decoder = ChunkedDecoder::new();
        let data = b"5\r\nhello\r\n0\r\n\r\n";
        let (consumed, complete) = decoder.decode(data).unwrap();
        assert_eq!(consumed, data.len());
        assert!(complete);
        assert_eq!(decoder.take_body(), b"hello");
    }

    #[test]
    fn decode_multiple_chunks() {
        let mut decoder = ChunkedDecoder::new();
        let data = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let (_, complete) = decoder.decode(data).unwrap();
        assert!(complete);
        assert_eq!(decoder.take_body(), b"hello world");
    }

    #[test]
    fn decode_accepts_the_exact_aggregate_output_boundary() {
        let mut decoder = ChunkedDecoder::with_max_output_size(5);
        let data = b"2\r\nhe\r\n3\r\nllo\r\n0\r\n\r\n";

        let (consumed, complete) = decoder.decode(data).unwrap();

        assert_eq!(consumed, data.len());
        assert!(complete);
        assert_eq!(decoder.take_body(), b"hello");
    }

    #[test]
    fn decode_rejects_an_aggregate_output_over_the_limit_before_payload() {
        let mut decoder = ChunkedDecoder::with_max_output_size(4);
        let first = b"3\r\nabc\r\n";
        let second_header = b"2\r\n";

        assert_eq!(decoder.decode(first).unwrap(), (first.len(), false));
        let error = decoder.decode(second_header).unwrap_err();

        assert!(matches!(
            error,
            HttpError::RawResponseBodyTooLarge { limit: 4 }
        ));
        assert_eq!(decoder.take_body(), b"abc");
        assert!(decoder.decode(b"0\r\n\r\n").is_err());
        assert!(!decoder.is_complete());
    }

    #[test]
    fn taking_output_does_not_restore_the_per_message_budget() {
        let mut decoder = ChunkedDecoder::with_max_output_size(4);
        let first = b"3\r\nabc\r\n";
        let second_header = b"2\r\n";

        assert_eq!(decoder.decode(first).unwrap(), (first.len(), false));
        assert_eq!(decoder.take_body(), b"abc");

        let error = decoder.decode(second_header).unwrap_err();
        assert!(matches!(
            error,
            HttpError::RawResponseBodyTooLarge { limit: 4 }
        ));
        assert!(decoder.take_body().is_empty());
        assert_eq!(decoder.total_output_bytes, 3);
    }

    #[test]
    fn default_uses_the_crate_raw_response_limit() {
        let decoder = ChunkedDecoder::default();

        assert_eq!(decoder.max_output_size, DEFAULT_MAX_RAW_RESPONSE_BODY_SIZE);
        assert_eq!(decoder.total_output_bytes, 0);
    }

    #[test]
    fn decode_extensions_and_every_trailer_line_at_all_split_points() {
        let data = b"5; name=\"value\"\r\nhello\r\n0; done=yes\r\nX-One: 1\r\nX-Two: 2\r\n\r\n";
        for split in 0..=data.len() {
            let mut decoder = ChunkedDecoder::new();
            let (first_consumed, first_complete) = decoder.decode(&data[..split]).unwrap();
            assert_eq!(first_consumed, split);
            assert_eq!(first_complete, split == data.len());
            let (second_consumed, complete) = decoder.decode(&data[split..]).unwrap();
            assert_eq!(second_consumed, data.len() - split);
            assert!(complete);
            assert_eq!(decoder.take_body(), b"hello");
        }
    }

    #[test]
    fn decode_accepts_signature_sized_chunk_extensions() {
        let signature = "a".repeat(64);
        let data = format!("1;chunk-signature={signature}\r\nx\r\n0\r\n\r\n");
        let mut decoder = ChunkedDecoder::new();
        let (consumed, complete) = decoder.decode(data.as_bytes()).unwrap();
        assert_eq!(consumed, data.len());
        assert!(complete);
        assert_eq!(decoder.take_body(), b"x");
    }

    #[test]
    fn decode_rejects_ambiguous_chunk_framing() {
        for body in [
            b"5\nhello\n0\n\n".as_slice(),
            b" 5\r\nhello\r\n0\r\n\r\n",
            b"5; bad name=value\r\nhello\r\n0\r\n\r\n",
            b"5\r\nhelloXX\r\n0\r\n\r\n",
            b"0\r\nBad Name: value\r\n\r\n",
        ] {
            assert!(matches!(
                ChunkedDecoder::new().decode(body),
                Err(HttpError::InvalidChunkEncoding)
            ));
        }
    }

    #[test]
    fn decode_rejects_an_oversized_trailer_section() {
        let mut encoded = b"0\r\nX-Big: ".to_vec();
        encoded.extend(std::iter::repeat_n(b'a', MAX_TRAILER_SECTION_SIZE));
        encoded.extend_from_slice(b"\r\n\r\n");

        assert!(matches!(
            ChunkedDecoder::new().decode(&encoded),
            Err(HttpError::HeaderTooLarge)
        ));
    }

    #[test]
    fn roundtrip() {
        let original = b"hello world";
        let mut encoded = encode_chunk(&original[..5]);
        encoded.extend_from_slice(&encode_chunk(&original[5..]));
        encoded.extend_from_slice(&encode_last_chunk());

        let mut decoder = ChunkedDecoder::new();
        let (_, complete) = decoder.decode(&encoded).unwrap();
        assert!(complete);
        assert_eq!(decoder.take_body(), original);
    }
}
