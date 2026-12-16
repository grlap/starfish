//! HTTP/1.1 request and response serialization (RFC 9112).
//!
//! Encodes `http::Request` and `http::Response` into wire-format bytes while
//! suppressing response content and framing forbidden by the request method or
//! response status. Caller-supplied Content-Length values are parsed as strict
//! decimal list values, required to agree, checked against each body-bearing
//! buffered message, and emitted once in canonical form.
//! Response status codes must lie in the same 100–599 range as the parser accepts.

use std::io::Write as IoWrite;

use super::{chunked, parse_content_length, parse_transfer_coding_names};
use crate::error::HttpError;

fn buffered_body_len(body: &[u8]) -> Result<u64, HttpError> {
    u64::try_from(body.len())
        .map_err(|_| HttpError::Parse("buffered body length exceeds u64".into()))
}

fn validate_transfer_encoding(
    headers: &http::HeaderMap,
    body_bearing: bool,
) -> Result<bool, HttpError> {
    if !headers.contains_key(http::header::TRANSFER_ENCODING) {
        return Ok(false);
    }

    let mut codings = Vec::new();
    for value in headers.get_all(http::header::TRANSFER_ENCODING) {
        codings.extend(parse_transfer_coding_names(value.as_bytes())?);
    }
    if codings.is_empty() {
        return Err(HttpError::Parse(
            "Transfer-Encoding field contains no coding".into(),
        ));
    }
    if body_bearing {
        if codings.len() != 1 || !codings[0].eq_ignore_ascii_case("chunked") {
            return Err(HttpError::UnsupportedTransferCoding {
                coding: codings
                    .iter()
                    .find(|coding| !coding.eq_ignore_ascii_case("chunked"))
                    .copied()
                    .unwrap_or("repeated chunked")
                    .to_owned(),
            });
        }
    } else {
        let mut chunked_position = None;
        for (position, coding) in codings.iter().enumerate() {
            if coding.eq_ignore_ascii_case("chunked")
                && chunked_position.replace(position).is_some()
            {
                return Err(HttpError::Parse(
                    "chunked Transfer-Encoding metadata cannot be repeated".into(),
                ));
            }
        }
        if chunked_position.is_some_and(|position| position + 1 != codings.len()) {
            return Err(HttpError::Parse(
                "chunked must be the final Transfer-Encoding metadata coding".into(),
            ));
        }
    }
    Ok(body_bearing)
}

fn append_chunked_body(bytes: &mut Vec<u8>, body: &[u8]) {
    if !body.is_empty() {
        bytes.extend_from_slice(&chunked::encode_chunk(body));
    }
    bytes.extend_from_slice(&chunked::encode_last_chunk());
}

/// Encode an HTTP/1.1 request into wire bytes.
///
/// Format: `METHOD SP URI SP HTTP/1.1 CRLF headers CRLF body`
///
/// A body-bearing `Transfer-Encoding` must be exactly one `chunked` coding;
/// the buffered body is serialized as one data chunk plus the final zero
/// chunk. Other transfer-coding chains are rejected rather than emitted with
/// inconsistent framing. A caller-supplied Content-Length must equal the
/// buffered body length; repeated equal values are emitted once.
pub fn encode_request(req: &http::Request<Vec<u8>>) -> Result<Vec<u8>, HttpError> {
    let mut buf = Vec::with_capacity(256);
    let encode_chunked = validate_transfer_encoding(req.headers(), true)?;
    let content_length = parse_content_length(req.headers())?;
    let body_len = buffered_body_len(req.body())?;
    if encode_chunked && content_length.is_some() {
        return Err(HttpError::Parse(
            "Transfer-Encoding and Content-Length cannot be combined".into(),
        ));
    }
    if !encode_chunked && content_length.is_some_and(|length| length != body_len) {
        return Err(HttpError::Parse(
            "Content-Length does not match the buffered request body".into(),
        ));
    }

    let supplied_host = super::checked_host_field(req.headers())?;
    let host = super::target_authority(req.method(), req.uri())?
        .or(supplied_host)
        .unwrap_or("");

    // Request line
    let _ = write!(buf, "{} {} HTTP/1.1\r\n", req.method(), req.uri());

    let _ = write!(buf, "host: {host}\r\n");

    // Headers
    for (name, value) in req.headers() {
        // Emit at most one canonical Content-Length after validating every
        // caller-supplied field value against the complete buffered body.
        if name == http::header::CONTENT_LENGTH || name == http::header::HOST {
            continue;
        }
        buf.extend_from_slice(name.as_str().as_bytes());
        buf.extend_from_slice(b": ");
        buf.extend_from_slice(value.as_bytes());
        buf.extend_from_slice(b"\r\n");
    }

    if !encode_chunked && (content_length.is_some() || body_len != 0) {
        let _ = write!(buf, "Content-Length: {body_len}\r\n");
    }

    buf.extend_from_slice(b"\r\n");

    let mut bytes = buf;
    if encode_chunked {
        append_chunked_body(&mut bytes, req.body());
    } else if !req.body().is_empty() {
        bytes.extend_from_slice(req.body());
    }
    Ok(bytes)
}

/// Encode an HTTP/1.1 response into wire bytes.
///
/// Format: `HTTP/1.1 SP status SP reason CRLF headers CRLF body`
///
/// A body-bearing `Transfer-Encoding` must be exactly one `chunked` coding;
/// metadata-only 304 responses retain descriptive transfer codings without
/// serializing content, but still require `chunked` to occur at most once and
/// only as the final coding. Body-bearing Content-Length values must equal the
/// buffered body length and are emitted once; a descriptive 304 length may
/// describe the suppressed representation.
///
/// This standalone function cannot infer that a response answers `HEAD` and
/// therefore treats ordinary statuses as body-bearing. [`super::server::H1Server`]
/// uses its method-aware encoder path to suppress `HEAD` response content.
pub fn encode_response(resp: &http::Response<Vec<u8>>) -> Result<Vec<u8>, HttpError> {
    encode_response_for_method(resp, None)
}

/// Encode an HTTP/1.1 response using the originating request method.
///
/// A response to `HEAD` carries the same representation metadata that a `GET`
/// response would carry, but never serializes content bytes.
pub(crate) fn encode_response_for_method(
    resp: &http::Response<Vec<u8>>,
    request_method: Option<&http::Method>,
) -> Result<Vec<u8>, HttpError> {
    let mut buf = Vec::with_capacity(256);
    if resp.status().as_u16() > 599 {
        return Err(HttpError::Parse("response status outside 100..=599".into()));
    }
    let response_to_head = request_method == Some(&http::Method::HEAD);
    let status_forbids_content = crate::response_status_forbids_content(resp.status());
    let status_forbids_framing =
        resp.status().is_informational() || resp.status() == http::StatusCode::NO_CONTENT;
    let reset_content = resp.status() == http::StatusCode::RESET_CONTENT;
    let transfer_encoding_is_metadata = response_to_head
        || resp.status() == http::StatusCode::NOT_MODIFIED
        || status_forbids_framing
        || reset_content;
    let encode_chunked =
        validate_transfer_encoding(resp.headers(), !transfer_encoding_is_metadata)?;
    let has_transfer_encoding = resp.headers().contains_key(http::header::TRANSFER_ENCODING);
    let content_length = parse_content_length(resp.headers())?;
    let body_len = buffered_body_len(resp.body())?;
    if has_transfer_encoding
        && content_length.is_some()
        && !status_forbids_framing
        && !reset_content
    {
        return Err(HttpError::Parse(
            "Transfer-Encoding and Content-Length cannot be combined".into(),
        ));
    }
    let descriptive_content_length =
        response_to_head || resp.status() == http::StatusCode::NOT_MODIFIED;
    if !has_transfer_encoding
        && !status_forbids_framing
        && !reset_content
        && !descriptive_content_length
        && content_length.is_some_and(|length| length != body_len)
    {
        return Err(HttpError::Parse(
            "Content-Length does not match the buffered response body".into(),
        ));
    }

    // Status line
    let reason = resp.status().canonical_reason().unwrap_or("Unknown");
    let _ = write!(buf, "HTTP/1.1 {} {}\r\n", resp.status().as_u16(), reason,);

    // Headers
    for (name, value) in resp.headers() {
        // RFC 9110 §8.6 and RFC 9112 §6.1: 1xx and 204 responses cannot
        // carry Content-Length or Transfer-Encoding. A 304 may retain either as
        // descriptive metadata for the selected representation, but it still
        // cannot carry content.
        // RFC 9110 section 15.3.6 forbids content on 205. Emit a canonical
        // fixed zero length rather than preserving caller-supplied framing.
        if (status_forbids_framing || reset_content)
            && (name == http::header::CONTENT_LENGTH || name == http::header::TRANSFER_ENCODING)
        {
            continue;
        }
        // Emit at most one canonical Content-Length below. HEAD and 304 may
        // preserve a validated descriptive length that differs from this
        // response object's suppressed buffered body.
        if name == http::header::CONTENT_LENGTH {
            continue;
        }
        buf.extend_from_slice(name.as_str().as_bytes());
        buf.extend_from_slice(b": ");
        buf.extend_from_slice(value.as_bytes());
        buf.extend_from_slice(b"\r\n");
    }

    // Add Content-Length if not present
    if reset_content {
        buf.extend_from_slice(b"Content-Length: 0\r\n");
    } else if !status_forbids_framing
        && resp.status() != http::StatusCode::NOT_MODIFIED
        && !has_transfer_encoding
    {
        let emitted_length = if response_to_head {
            content_length.unwrap_or(body_len)
        } else {
            body_len
        };
        let _ = write!(buf, "Content-Length: {emitted_length}\r\n");
    } else if resp.status() == http::StatusCode::NOT_MODIFIED && !has_transfer_encoding {
        if let Some(content_length) = content_length {
            let _ = write!(buf, "Content-Length: {content_length}\r\n");
        }
    }

    buf.extend_from_slice(b"\r\n");

    let mut bytes = buf;
    if encode_chunked {
        append_chunked_body(&mut bytes, resp.body());
    } else if !status_forbids_content && !response_to_head && !resp.body().is_empty() {
        bytes.extend_from_slice(resp.body());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_specific_targets_agree_on_send_and_receive() {
        for (method, target, valid) in [
            ("CONNECT", "example.test:443", true),
            ("CONNECT", "[::1]:65535", true),
            ("CONNECT", "example.test", false),
            ("CONNECT", "[::1]", false),
            ("CONNECT", "example.test:", false),
            ("CONNECT", "example.test:65536", false),
            ("CONNECT", "/path", false),
            ("CONNECT", "https://example.test:443/path", false),
            ("GET", "example.test:443", false),
            ("GET", "*", false),
            ("OPTIONS", "*", true),
            ("GET", "/path", true),
            ("GET", "http://example.test/path", true),
        ] {
            let request = http::Request::builder()
                .method(method)
                .uri(target)
                .header("Host", "example.test")
                .body(Vec::new())
                .unwrap();
            assert_eq!(
                encode_request(&request).is_ok(),
                valid,
                "send {method} {target}"
            );
            let wire = format!("{method} {target} HTTP/1.1\r\nHost: example.test\r\n\r\n");
            let mut parser = crate::h1::parser::RequestParser::new();
            if valid {
                assert_eq!(parser.feed(wire.as_bytes()).unwrap(), (wire.len(), true));
                if method == "CONNECT" {
                    let request = parser.take_request().unwrap();
                    assert_eq!(request.uri().authority().unwrap().as_str(), target);
                    assert_eq!(request.headers()["host"], target);
                }
            } else {
                assert!(
                    parser.feed(wire.as_bytes()).is_err(),
                    "receive {method} {target}"
                );
            }
        }
    }

    #[test]
    fn encoder_emits_one_host_using_the_target_authority() {
        for supplied in [None, Some("alias.test")] {
            let mut request = http::Request::get("http://[::1]:8080/resource");
            if let Some(host) = supplied {
                request = request.header("Host", host);
            }
            let wire = encode_request(&request.body(Vec::new()).unwrap()).unwrap();
            let text = std::str::from_utf8(&wire).unwrap();
            assert_eq!(
                text.lines()
                    .filter(|line| line.starts_with("host:"))
                    .collect::<Vec<_>>(),
                ["host: [::1]:8080"]
            );
        }
        let duplicate = http::Request::get("/")
            .header("Host", "one.test")
            .header("Host", "two.test")
            .body(Vec::new())
            .unwrap();
        assert!(encode_request(&duplicate).is_err());
    }

    #[test]
    fn encode_get_request() {
        let req = http::Request::builder()
            .method("GET")
            .uri("/index.html")
            .header("Host", "example.com")
            .body(Vec::new())
            .unwrap();

        let bytes = encode_request(&req).unwrap();
        let s = String::from_utf8(bytes).unwrap();
        assert!(s.starts_with("GET /index.html HTTP/1.1\r\n"));
        assert!(s.contains("host: example.com\r\n"));
        assert!(s.ends_with("\r\n\r\n"));
    }

    #[test]
    fn request_encoder_preserves_opaque_header_bytes() {
        let opaque = http::HeaderValue::from_bytes(b"\x80").unwrap();
        let req = http::Request::builder()
            .method("GET")
            .uri("/")
            .header("x-opaque", opaque)
            .body(Vec::new())
            .unwrap();

        let wire = encode_request(&req).unwrap();

        assert!(wire
            .windows(13)
            .any(|window| window == b"x-opaque: \x80\r\n"));
    }

    #[test]
    fn encode_post_with_body() {
        let body = b"hello world".to_vec();
        let req = http::Request::builder()
            .method("POST")
            .uri("/api")
            .body(body)
            .unwrap();

        let bytes = encode_request(&req).unwrap();
        let s = String::from_utf8(bytes).unwrap();
        assert!(s.contains("Content-Length: 11\r\n"));
        assert!(s.ends_with("hello world"));
    }

    #[test]
    fn response_encoder_enforces_parser_status_range() {
        let response = |code: u16| {
            http::Response::builder()
                .status(code)
                .body(Vec::new())
                .unwrap()
        };
        assert!(encode_response(&response(599))
            .unwrap()
            .starts_with(b"HTTP/1.1 599 "));
        assert!(matches!(
            encode_response(&response(600)),
            Err(HttpError::Parse(_))
        ));
    }

    #[test]
    fn encode_200_response() {
        let resp = http::Response::builder()
            .status(200)
            .header("Content-Type", "text/plain")
            .body(b"ok".to_vec())
            .unwrap();

        let bytes = encode_response(&resp).unwrap();
        let s = String::from_utf8(bytes).unwrap();
        assert!(s.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(s.contains("content-type: text/plain\r\n"));
        assert!(s.contains("Content-Length: 2\r\n"));
        assert!(s.ends_with("ok"));
    }

    #[test]
    fn response_encoder_preserves_opaque_header_bytes() {
        let opaque = http::HeaderValue::from_bytes(b"\x80").unwrap();
        let resp = http::Response::builder()
            .status(200)
            .header("x-opaque", opaque)
            .body(Vec::new())
            .unwrap();

        let wire = encode_response(&resp).unwrap();

        assert!(wire
            .windows(13)
            .any(|window| window == b"x-opaque: \x80\r\n"));
    }

    #[test]
    fn encode_request_with_transfer_encoding_emits_complete_chunked_body() {
        let req = http::Request::builder()
            .method("POST")
            .uri("/upload")
            .header("Transfer-Encoding", "chunked")
            .body(b"body".to_vec())
            .unwrap();

        let bytes = encode_request(&req).unwrap();
        let s = String::from_utf8(bytes).unwrap().to_ascii_lowercase();
        assert!(s.contains("transfer-encoding: chunked\r\n"));
        assert!(!s.contains("content-length:"));
        assert!(s.ends_with("\r\n\r\n4\r\nbody\r\n0\r\n\r\n"));

        let wire = encode_request(&req).unwrap();
        let mut parser = crate::h1::parser::RequestParser::new();
        let (consumed, complete) = parser.feed(&wire).unwrap();
        assert!(complete);
        assert_eq!(consumed, wire.len());
        assert_eq!(parser.take_request().unwrap().body(), b"body");
    }

    #[test]
    fn encode_response_with_transfer_encoding_emits_complete_chunked_body() {
        let resp = http::Response::builder()
            .status(200)
            .header("Transfer-Encoding", "chunked")
            .body(b"ok".to_vec())
            .unwrap();

        let bytes = encode_response(&resp).unwrap();
        let s = String::from_utf8(bytes).unwrap().to_ascii_lowercase();
        assert!(s.contains("transfer-encoding: chunked\r\n"));
        assert!(!s.contains("content-length:"));
        assert!(s.ends_with("\r\n\r\n2\r\nok\r\n0\r\n\r\n"));

        let wire = encode_response(&resp).unwrap();
        let mut parser = crate::h1::parser::ResponseParser::new();
        let (consumed, complete) = parser.feed(&wire).unwrap();
        assert!(complete);
        assert_eq!(consumed, wire.len());
        assert_eq!(parser.take_response().unwrap().body(), b"ok");
    }

    #[test]
    fn buffered_encoders_reject_unsupported_transfer_coding_chains() {
        let request = http::Request::builder()
            .method("POST")
            .uri("/upload")
            .header("Transfer-Encoding", "gzip, chunked")
            .body(b"encoded".to_vec())
            .unwrap();
        assert!(matches!(
            encode_request(&request),
            Err(HttpError::UnsupportedTransferCoding { ref coding }) if coding == "gzip"
        ));

        let response = http::Response::builder()
            .status(200)
            .header("Transfer-Encoding", "chunked, chunked")
            .body(b"body".to_vec())
            .unwrap();
        assert!(matches!(
            encode_response(&response),
            Err(HttpError::UnsupportedTransferCoding { ref coding }) if coding == "repeated chunked"
        ));
    }

    #[test]
    fn metadata_only_responses_reject_invalid_chunked_coding_order_or_repetition() {
        let not_modified = http::Response::builder()
            .status(http::StatusCode::NOT_MODIFIED)
            .header("Transfer-Encoding", "chunked, gzip")
            .body(Vec::new())
            .unwrap();
        assert!(matches!(
            encode_response(&not_modified),
            Err(HttpError::Parse(_))
        ));

        let repeated = http::Response::builder()
            .status(http::StatusCode::NOT_MODIFIED)
            .header("Transfer-Encoding", "gzip, chunked")
            .header("Transfer-Encoding", "chunked")
            .body(Vec::new())
            .unwrap();
        assert!(matches!(
            encode_response(&repeated),
            Err(HttpError::Parse(_))
        ));

        let head = http::Response::builder()
            .status(http::StatusCode::OK)
            .header("Transfer-Encoding", "chunked, gzip")
            .body(Vec::new())
            .unwrap();
        assert!(matches!(
            encode_response_for_method(&head, Some(&http::Method::HEAD)),
            Err(HttpError::Parse(_))
        ));
    }

    #[test]
    fn buffered_encoders_reject_transfer_encoding_with_content_length() {
        let request = http::Request::builder()
            .method("POST")
            .uri("/upload")
            .header("Transfer-Encoding", "chunked")
            .header("Content-Length", "4")
            .body(b"body".to_vec())
            .unwrap();
        assert!(matches!(encode_request(&request), Err(HttpError::Parse(_))));

        let response = http::Response::builder()
            .status(200)
            .header("Transfer-Encoding", "chunked")
            .header("Content-Length", "2")
            .body(b"ok".to_vec())
            .unwrap();
        assert!(matches!(
            encode_response(&response),
            Err(HttpError::Parse(_))
        ));
    }

    #[test]
    fn buffered_encoders_reject_lengths_that_do_not_match_the_body() {
        for declared in ["3", "5"] {
            let request = http::Request::builder()
                .method("POST")
                .uri("/upload")
                .header("Content-Length", declared)
                .body(b"body".to_vec())
                .unwrap();
            assert!(matches!(encode_request(&request), Err(HttpError::Parse(_))));

            let response = http::Response::builder()
                .status(200)
                .header("Content-Length", declared)
                .body(b"body".to_vec())
                .unwrap();
            assert!(matches!(
                encode_response(&response),
                Err(HttpError::Parse(_))
            ));
        }
    }

    #[test]
    fn buffered_encoders_validate_and_canonicalize_repeated_lengths() {
        let request = http::Request::builder()
            .method("POST")
            .uri("/upload")
            .header("Content-Length", "4")
            .header("Content-Length", "4, 4")
            .body(b"body".to_vec())
            .unwrap();
        let wire = String::from_utf8(encode_request(&request).unwrap()).unwrap();
        assert_eq!(wire.matches("Content-Length: 4\r\n").count(), 1);

        let response = http::Response::builder()
            .status(200)
            .header("Content-Length", "4")
            .header("Content-Length", "4, 4")
            .body(b"body".to_vec())
            .unwrap();
        let wire = String::from_utf8(encode_response(&response).unwrap()).unwrap();
        assert_eq!(wire.matches("Content-Length: 4\r\n").count(), 1);

        for invalid in ["body", "4, 5"] {
            let request = http::Request::builder()
                .method("POST")
                .uri("/upload")
                .header("Content-Length", invalid)
                .body(b"body".to_vec())
                .unwrap();
            assert!(matches!(encode_request(&request), Err(HttpError::Parse(_))));

            let response = http::Response::builder()
                .status(200)
                .header("Content-Length", invalid)
                .body(b"body".to_vec())
                .unwrap();
            assert!(matches!(
                encode_response(&response),
                Err(HttpError::Parse(_))
            ));
        }
    }

    #[test]
    fn encode_response_suppresses_forbidden_framing_and_content() {
        for status in [http::StatusCode::EARLY_HINTS, http::StatusCode::NO_CONTENT] {
            let resp = http::Response::builder()
                .status(status)
                .header("Transfer-Encoding", "chunked")
                .header("Content-Length", "7")
                .body(b"ignored".to_vec())
                .unwrap();

            let wire = String::from_utf8(encode_response(&resp).unwrap()).unwrap();
            let lower = wire.to_ascii_lowercase();
            assert!(!lower.contains("transfer-encoding:"));
            assert!(!lower.contains("content-length:"));
            assert!(wire.ends_with("\r\n\r\n"));
        }
    }

    #[test]
    fn encode_reset_content_canonicalizes_zero_length_and_suppresses_content() {
        let resp = http::Response::builder()
            .status(http::StatusCode::RESET_CONTENT)
            .header("Transfer-Encoding", "chunked")
            .header("Content-Length", "7")
            .body(b"ignored".to_vec())
            .unwrap();

        let wire = String::from_utf8(encode_response(&resp).unwrap()).unwrap();
        let lower = wire.to_ascii_lowercase();
        assert!(!lower.contains("transfer-encoding:"));
        assert!(lower.contains("content-length: 0\r\n"));
        assert!(wire.ends_with("\r\n\r\n"));
    }

    #[test]
    fn encode_not_modified_preserves_metadata_but_suppresses_content() {
        let resp = http::Response::builder()
            .status(http::StatusCode::NOT_MODIFIED)
            .header("Content-Length", "123")
            .body(b"ignored".to_vec())
            .unwrap();

        let wire = String::from_utf8(encode_response(&resp).unwrap()).unwrap();
        assert!(wire
            .to_ascii_lowercase()
            .contains("content-length: 123\r\n"));
        assert!(wire.ends_with("\r\n\r\n"));
    }

    #[test]
    fn encode_head_response_preserves_representation_length_but_suppresses_content() {
        let resp = http::Response::builder()
            .status(http::StatusCode::OK)
            .header("Content-Length", "123")
            .body(b"representation".to_vec())
            .unwrap();

        let wire = String::from_utf8(
            encode_response_for_method(&resp, Some(&http::Method::HEAD)).unwrap(),
        )
        .unwrap();
        assert!(wire.contains("Content-Length: 123\r\n"));
        assert!(wire.ends_with("\r\n\r\n"));
        assert!(!wire.ends_with("representation"));
    }

    #[test]
    fn encoded_no_content_response_round_trips_through_response_parser() {
        let resp = http::Response::builder()
            .status(http::StatusCode::NO_CONTENT)
            .body(Vec::new())
            .unwrap();
        let wire = encode_response(&resp).unwrap();
        let mut parser = crate::h1::parser::ResponseParser::new();

        let (consumed, complete) = parser.feed(&wire).unwrap();
        assert!(complete);
        assert_eq!(consumed, wire.len());
        assert_eq!(
            parser.take_response().unwrap().status(),
            http::StatusCode::NO_CONTENT
        );
    }
}
