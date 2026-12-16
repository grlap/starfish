//! HTTP/1.1 implementation (RFC 9112).
//!
//! Modules:
//! - [`parser`] — incremental request and response parsing
//! - [`encoder`] — request and response serialization
//! - [`chunked`] — chunked transfer-encoding codec
//! - [`connection`] — keep-alive connection management
//! - [`client`] — HTTP/1.1 client
//! - [`server`] — HTTP/1.1 server
//!
//! This module also owns the strict line, chunk-extension, and trailer-field
//! grammar shared by the incremental parsers and standalone chunked decoder.

// Test the guide verbatim while keeping its repository-relative links in Markdown.
#![cfg_attr(doctest, doc = include_str!("../../docs/http1.md"))]

pub mod chunked;
pub mod client;
pub mod connection;
pub mod encoder;
pub mod parser;
pub mod server;

use crate::error::HttpError;

pub(crate) const MAX_CHUNK_SIZE_LINE: usize = 1024;
// Allow small chunks on large transfers and keep a floor for short bodies
// with extensions. Framing never consumes the payload or trailer budgets.
const MIN_CHUNK_FRAMING: usize = 1024 * 1024;

struct ChunkFraming {
    limit: usize,
    used: usize,
}

impl ChunkFraming {
    fn new(body_limit: usize) -> Self {
        Self {
            limit: MIN_CHUNK_FRAMING.max(body_limit / 8),
            used: 0,
        }
    }

    // Charge a complete size line once, including extensions and CRLF.
    // A nonempty chunk also consumes a CRLF after its payload.
    fn accept(&mut self, line: &[u8]) -> Result<usize, HttpError> {
        let size = parse_chunk_size_line(line)?;
        let cost = line.len() + 2 + if size == 0 { 0 } else { 2 };
        if cost > self.limit - self.used {
            return Err(HttpError::ChunkFramingTooLarge { limit: self.limit });
        }
        self.used += cost;
        Ok(size)
    }
}
pub(crate) const MAX_TRAILER_SECTION_SIZE: usize = 8 * 1024;
pub(crate) const MAX_EMPTY_TRANSFER_CODING_ELEMENTS: usize = 16;

fn checked_host_field(headers: &http::HeaderMap) -> Result<Option<&str>, HttpError> {
    let mut values = headers.get_all(http::header::HOST).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(HttpError::Parse("duplicate Host field".into()));
    }
    value
        .to_str()
        .ok()
        .filter(|value| value.is_empty() || crate::valid_host_authority(value, false))
        .map(Some)
        .ok_or_else(|| HttpError::Parse("invalid Host field".into()))
}

fn target_authority<'a>(
    method: &http::Method,
    uri: &'a http::Uri,
) -> Result<Option<&'a str>, HttpError> {
    let connect = method == http::Method::CONNECT;
    if connect && (uri.scheme().is_some() || uri.path_and_query().is_some()) {
        return Err(HttpError::Parse(
            "CONNECT requires an authority-form host:port target".into(),
        ));
    }
    let Some(authority) = uri.authority() else {
        if connect || (uri.path() == "*" && method != http::Method::OPTIONS) {
            return Err(HttpError::Parse("invalid request target for method".into()));
        }
        return Ok(None);
    };
    if !connect && uri.scheme().is_none() {
        return Err(HttpError::Parse(
            "authority-form target requires CONNECT".into(),
        ));
    }
    let value = authority.as_str();
    if !crate::valid_host_authority(value, connect) {
        return Err(HttpError::Parse("invalid request target authority".into()));
    }
    Ok(Some(value))
}

fn trim_ows(value: &[u8]) -> &[u8] {
    let start = value
        .iter()
        .position(|byte| !matches!(byte, b' ' | b'\t'))
        .unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|byte| !matches!(byte, b' ' | b'\t'))
        .map_or(start, |index| index + 1);
    &value[start..end]
}

fn parse_content_length(headers: &http::HeaderMap) -> Result<Option<u64>, HttpError> {
    let mut expected = None;
    for value in headers.get_all(http::header::CONTENT_LENGTH) {
        for element in value.as_bytes().split(|byte| *byte == b',') {
            let element = trim_ows(element);
            if element.is_empty() || !element.iter().all(u8::is_ascii_digit) {
                return Err(HttpError::Parse(
                    "invalid Content-Length: must contain only decimal digits".into(),
                ));
            }
            let parsed = element.iter().try_fold(0u64, |value, digit| {
                value
                    .checked_mul(10)
                    .and_then(|value| value.checked_add(u64::from(*digit - b'0')))
            });
            let Some(parsed) = parsed else {
                return Err(HttpError::Parse(
                    "invalid Content-Length: value overflows u64".into(),
                ));
            };
            if expected.is_some_and(|expected| expected != parsed) {
                return Err(HttpError::Parse(
                    "conflicting Content-Length field values".into(),
                ));
            }
            expected = Some(parsed);
        }
    }
    Ok(expected)
}

fn has_header_token(headers: &http::HeaderMap, name: &str, expected: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .flat_map(|value| value.as_bytes().split(|&byte| byte == b','))
        .any(|token| trim_ows(token).eq_ignore_ascii_case(expected.as_bytes()))
}

fn connection_requests_close(headers: &http::HeaderMap) -> bool {
    has_header_token(headers, "connection", "close")
}

/// Return a completed HTTP line only when it ends in CRLF.
pub(crate) fn strip_strict_crlf(buf: &[u8]) -> Result<Option<&[u8]>, ()> {
    if buf.last() != Some(&b'\n') {
        return Ok(None);
    }
    if buf.len() < 2 || buf[buf.len() - 2] != b'\r' {
        return Err(());
    }
    let content = &buf[..buf.len() - 2];
    if content.contains(&b'\r') || content.contains(&b'\n') {
        return Err(());
    }
    Ok(Some(content))
}

/// Return a completed chunk-framing line only when it ends in CRLF.
pub(crate) fn strip_chunk_crlf(buf: &[u8]) -> Result<Option<&[u8]>, HttpError> {
    strip_strict_crlf(buf).map_err(|()| HttpError::InvalidChunkEncoding)
}

/// Parse an RFC 9112 chunk-size line, including validated chunk extensions.
pub(crate) fn parse_chunk_size_line(line: &[u8]) -> Result<usize, HttpError> {
    let digits_end = line
        .iter()
        .position(|byte| !byte.is_ascii_hexdigit())
        .unwrap_or(line.len());
    if digits_end == 0 {
        return Err(HttpError::InvalidChunkEncoding);
    }

    let digits =
        std::str::from_utf8(&line[..digits_end]).map_err(|_| HttpError::InvalidChunkEncoding)?;
    let size = usize::from_str_radix(digits, 16).map_err(|_| HttpError::InvalidChunkEncoding)?;

    let mut pos = digits_end;
    while pos < line.len() {
        skip_ows(line, &mut pos);
        if pos == line.len() || line[pos] != b';' {
            return Err(HttpError::InvalidChunkEncoding);
        }
        pos += 1;
        skip_ows(line, &mut pos);
        if !consume_token(line, &mut pos) {
            return Err(HttpError::InvalidChunkEncoding);
        }
        let before_equals_ows = pos;
        skip_ows(line, &mut pos);
        if pos == line.len() && pos > before_equals_ows {
            return Err(HttpError::InvalidChunkEncoding);
        }

        if pos < line.len() && line[pos] == b'=' {
            pos += 1;
            skip_ows(line, &mut pos);
            if pos < line.len() && line[pos] == b'"' {
                consume_quoted_string(line, &mut pos)?;
            } else if !consume_token(line, &mut pos) {
                return Err(HttpError::InvalidChunkEncoding);
            }
            let before_next_extension_ows = pos;
            skip_ows(line, &mut pos);
            if pos == line.len() && pos > before_next_extension_ows {
                return Err(HttpError::InvalidChunkEncoding);
            }
        }
    }

    Ok(size)
}

/// Validate one trailer field line without accepting whitespace in its name.
pub(crate) fn validate_trailer_line(line: &[u8]) -> Result<(), HttpError> {
    let colon = line
        .iter()
        .position(|byte| *byte == b':')
        .ok_or(HttpError::InvalidChunkEncoding)?;
    if colon == 0 {
        return Err(HttpError::InvalidChunkEncoding);
    }

    let name = http::header::HeaderName::from_bytes(&line[..colon])
        .map_err(|_| HttpError::InvalidChunkEncoding)?;
    if name == http::header::CONTENT_LENGTH
        || name == http::header::TRANSFER_ENCODING
        || name == http::header::TRAILER
    {
        return Err(HttpError::InvalidChunkEncoding);
    }
    // All current callers discard validated trailers. If trailers are ever
    // surfaced or merged into the message headers, widen this deny list to
    // every field RFC 9110 section 6.5.1 forbids in a trailer section.
    http::HeaderValue::from_bytes(&line[colon + 1..])
        .map_err(|_| HttpError::InvalidChunkEncoding)?;
    Ok(())
}

/// Validate a comma-separated Transfer-Encoding value.
///
/// HEAD and 304 responses may describe the transfer codings that would have
/// applied to a corresponding body even when this client does not consume one.
pub(crate) fn parse_transfer_coding_names(line: &[u8]) -> Result<Vec<&str>, HttpError> {
    let invalid = || HttpError::Parse("invalid Transfer-Encoding".into());
    let mut pos = 0;
    let mut codings = Vec::new();
    let mut empty_elements = 0usize;

    loop {
        skip_ows(line, &mut pos);
        if pos == line.len() {
            let ends_after_comma = line[..pos]
                .iter()
                .rev()
                .find(|byte| !matches!(byte, b' ' | b'\t'))
                == Some(&b',');
            if codings.is_empty() || ends_after_comma {
                empty_elements += 1;
                if empty_elements > MAX_EMPTY_TRANSFER_CODING_ELEMENTS {
                    return Err(invalid());
                }
            }
            return Ok(codings);
        }
        if line[pos] == b',' {
            empty_elements += 1;
            if empty_elements > MAX_EMPTY_TRANSFER_CODING_ELEMENTS {
                return Err(invalid());
            }
            pos += 1;
            continue;
        }

        let coding_start = pos;
        if !consume_token(line, &mut pos) {
            return Err(invalid());
        }
        // consume_token matched only ASCII token bytes.
        let name = std::str::from_utf8(&line[coding_start..pos]).map_err(|_| invalid())?;
        codings.push(name);

        loop {
            skip_ows(line, &mut pos);
            if pos == line.len() || line[pos] == b',' {
                break;
            }
            // RFC 9112 section 7.1 defines no parameters for chunked.
            if line[pos] != b';' || name.eq_ignore_ascii_case("chunked") {
                return Err(invalid());
            }
            pos += 1;
            skip_ows(line, &mut pos);
            if !consume_token(line, &mut pos) {
                return Err(invalid());
            }
            skip_ows(line, &mut pos);
            if pos == line.len() || line[pos] != b'=' {
                return Err(invalid());
            }
            pos += 1;
            skip_ows(line, &mut pos);
            if pos < line.len() && line[pos] == b'"' {
                consume_quoted_string(line, &mut pos).map_err(|_| invalid())?;
            } else if !consume_token(line, &mut pos) {
                return Err(invalid());
            }
        }

        skip_ows(line, &mut pos);
        if pos == line.len() {
            return Ok(codings);
        }
        if line[pos] != b',' {
            return Err(invalid());
        }
        pos += 1;
    }
}

fn skip_ows(line: &[u8], pos: &mut usize) {
    while *pos < line.len() && matches!(line[*pos], b' ' | b'\t') {
        *pos += 1;
    }
}

fn consume_token(line: &[u8], pos: &mut usize) -> bool {
    let start = *pos;
    while *pos < line.len() && is_tchar(line[*pos]) {
        *pos += 1;
    }
    *pos > start
}

fn consume_quoted_string(line: &[u8], pos: &mut usize) -> Result<(), HttpError> {
    debug_assert_eq!(line.get(*pos), Some(&b'"'));
    *pos += 1;
    while *pos < line.len() {
        match line[*pos] {
            b'"' => {
                *pos += 1;
                return Ok(());
            }
            b'\\' => {
                *pos += 1;
                if *pos == line.len() || !is_text_octet(line[*pos]) {
                    return Err(HttpError::InvalidChunkEncoding);
                }
                *pos += 1;
            }
            byte if is_qdtext(byte) => *pos += 1,
            _ => return Err(HttpError::InvalidChunkEncoding),
        }
    }
    Err(HttpError::InvalidChunkEncoding)
}

fn is_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn is_qdtext(byte: u8) -> bool {
    matches!(byte, b'\t' | b' ' | b'!' | b'#'..=b'[' | b']'..=b'~' | 0x80..=0xff)
}

/// HTAB, SP, visible ASCII or obs-text, as allowed in quoted pairs and reason phrases.
fn is_text_octet(byte: u8) -> bool {
    matches!(byte, b'\t' | b' '..=b'~' | 0x80..=0xff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_crlf_rejects_embedded_line_endings() {
        assert_eq!(
            strip_strict_crlf(b"valid\r\n").unwrap(),
            Some(b"valid".as_slice())
        );
        assert!(strip_strict_crlf(b"embedded\nline\r\n").is_err());
        assert!(strip_strict_crlf(b"embedded\rline\r\n").is_err());
    }

    #[test]
    fn chunk_size_extensions_follow_the_rfc_grammar() {
        assert_eq!(parse_chunk_size_line(b"a;foo; bar = token").unwrap(), 10);
        assert_eq!(
            parse_chunk_size_line(br#"10;name="quoted\" value""#).unwrap(),
            16
        );

        for malformed in [
            b" 5".as_slice(),
            b"+5",
            b"5 ",
            b"5;",
            b"5; name=",
            b"5;name=\"unterminated",
            b"5;bad name=value",
            b"5;name ",
            b"5;name=value ",
        ] {
            assert!(matches!(
                parse_chunk_size_line(malformed),
                Err(HttpError::InvalidChunkEncoding)
            ));
        }
    }

    #[test]
    fn trailer_names_are_exact_http_tokens() {
        assert!(validate_trailer_line(b"X-Checksum: abc").is_ok());
        for malformed in [
            b"X-Checksum : abc".as_slice(),
            b": abc",
            b"bad name: abc",
            b"missing-colon",
            b"Content-Length: 5",
            b"Transfer-Encoding: chunked",
            b"Trailer: X-Checksum",
        ] {
            assert!(matches!(
                validate_trailer_line(malformed),
                Err(HttpError::InvalidChunkEncoding)
            ));
        }
    }

    #[test]
    fn all_chunk_readers_charge_framing_once_across_splits() {
        // A size line with a 1016-byte extension value and the delimiter
        // following one payload byte together cost 1024 framing bytes.
        let full = format!("1;v={}\r\nx\r\n", "a".repeat(1016));
        for (body_limit, extra) in [(1024, 0), (1024, 1), (64 * MIN_CHUNK_FRAMING, 1)] {
            let mut request = parser::RequestParser::with_max_raw_request_body_size(body_limit);
            request
                .feed(b"POST / HTTP/1.1\r\nHost: test\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap();
            let mut response = parser::ResponseParser::with_max_raw_response_body_size(body_limit);
            response
                .feed(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap();
            let mut decoder = chunked::ChunkedDecoder::with_max_output_size(body_limit);
            for _ in 1..MIN_CHUNK_FRAMING / 1024 {
                for piece in full.as_bytes().chunks(317) {
                    request.feed(piece).unwrap();
                    response.feed(piece).unwrap();
                    decoder.decode(piece).unwrap();
                }
                assert_eq!(decoder.take_body(), b"x");
            }
            // Leave exactly three bytes (or one too few) for the final size line.
            let last = format!("1;v={}\r\nx\r\n0\r", "b".repeat(1013 + extra));
            request.feed(last.as_bytes()).unwrap();
            response.feed(last.as_bytes()).unwrap();
            decoder.decode(last.as_bytes()).unwrap();
            for result in [
                request.feed(b"\n\r\n"),
                response.feed(b"\n\r\n"),
                decoder.decode(b"\n\r\n"),
            ] {
                if extra == 0 || body_limit > 1024 {
                    assert_eq!(result.unwrap(), (3, true));
                } else {
                    assert!(matches!(
                        result,
                        Err(HttpError::ChunkFramingTooLarge {
                            limit: MIN_CHUNK_FRAMING
                        })
                    ));
                }
            }
        }
    }

    #[test]
    fn chunk_framing_scales_with_the_payload_ceiling() {
        for (max, expected) in [
            (0, MIN_CHUNK_FRAMING),
            (64 << 20, 8 << 20),
            (1 << 30, 128 << 20),
            (usize::MAX, usize::MAX / 8),
        ] {
            let mut framing = ChunkFraming::new(max);
            assert_eq!(framing.limit, expected);
            framing.used = expected - 6;
            assert_eq!(framing.accept(b"32").unwrap(), 50);
            assert!(
                matches!(framing.accept(b"0"), Err(HttpError::ChunkFramingTooLarge { limit }) if limit == expected)
            );
        }
    }

    #[test]
    fn transfer_coding_metadata_uses_http_list_grammar() {
        for valid in [
            "",
            ",chunked",
            "gzip,",
            "gzip,, chunked",
            "gzip, chunked",
            "custom; level=fast, chunked",
            "custom; note=\"quoted, value\", chunked",
        ] {
            parse_transfer_coding_names(valid.as_bytes()).unwrap();
        }

        for invalid in ["bad name", "custom; flag"] {
            assert!(parse_transfer_coding_names(invalid.as_bytes()).is_err());
        }

        let excessive_empty = ",".repeat(MAX_EMPTY_TRANSFER_CODING_ELEMENTS + 1);
        assert!(parse_transfer_coding_names(excessive_empty.as_bytes()).is_err());

        assert_eq!(
            parse_transfer_coding_names(b"custom; note=\"a,b\", gzip, chunked").unwrap(),
            ["custom", "gzip", "chunked"]
        );
    }
}
