//! Shared request/response content-coding helpers.
//!
//! A 206 response keeps its coded representation and range metadata.
//! Response decoding is deliberately bounded. Supported coding layers are
//! composed into one streaming reader so the public ceiling applies to the
//! final representation rather than to each intermediate representation. A
//! small fixed layer limit and a shared cumulative-byte budget bound raw encoded
//! input, nested decoder output, coding-frame overhead, and decoder read-ahead.
//! Codec state is bounded per response: Brotli permits its standard 16 MiB
//! maximum, while Zstandard windows use the remaining ceiling-derived schedule
//! with an 8 MiB interoperability floor. The default ceiling permits at most
//! 64 MiB of aggregate window state per in-flight response. A shared
//! per-reactor-thread ledger additionally caps the window state reserved by
//! all concurrently in-flight decodes at
//! [`DECODER_WINDOW_AGGREGATE_BUDGET`]; a decode whose Brotli/Zstandard
//! reservation does not fit waits before allocating codec state, up to 64
//! waiting tasks per reactor thread.
//! Brotli headers are checked before its infallible ring allocation, and the
//! non-standard large-window extension is rejected. Repeated field lines
//! are combined in order and coding tokens are matched case-insensitively.
//! Gzip and Zstandard accept their standard concatenated-member/frame forms;
//! Brotli has no corresponding standard member concatenation, so any bytes
//! after its completed stream are rejected as trailing data.
//! The final reader uses a one-byte probe to distinguish exact-limit
//! EOF from an over-limit body without ever appending an excess byte.
//! Decoding is cooperative: the decode loop yields to its reactor after every
//! [`DECODE_WORK_SLICE_BYTES`] of metered input/layer-output work. Both
//! raw input and intermediate readers can pause at a slice boundary even when
//! the final body is empty. Outside a reactor, the same readers run synchronously.

use std::cell::Cell;
use std::error::Error;
use std::fmt;
use std::io::{self, BufReader, Cursor, Read};
use std::rc::Rc;

use starfish_reactor::reactor::{cooperative_yield, Reactor};

use crate::error::{ContentDecodingError, HttpError};

/// A response content-coding supported by Starfish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ContentCoding {
    /// Gzip content coding.
    Gzip,
    /// Brotli content coding.
    Brotli,
    /// Zstandard content coding.
    Zstandard,
}

impl fmt::Display for ContentCoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Gzip => "gzip",
            Self::Brotli => "br",
            Self::Zstandard => "zstd",
        })
    }
}

const DEFAULT_ACCEPT_ENCODING: &str = "gzip, br, zstd";

/// Default maximum size of a response body after content decoding (64 MiB).
///
/// Decoding also enforces a three-layer cap, a shared cumulative-byte budget,
/// and per-response Brotli/Zstandard decoder-window bounds. Raw wire-body
/// ceilings and cooperative decode slicing are separate policies.
pub const DEFAULT_MAX_DECODED_BODY_SIZE: usize = 64 * 1024 * 1024;

/// Maximum number of non-identity Content-Encoding layers accepted.
const MAX_CONTENT_ENCODING_LAYERS: usize = 3;

/// Base allowance for coding headers and decoder read-ahead.
pub(crate) const STACKED_ENCODING_OVERHEAD_ALLOWANCE: usize = 256 * 1024;

/// Additional headroom is 1/64 of the configured final-body ceiling.
const STACKED_ENCODING_OVERHEAD_DIVISOR: usize = 64;

/// Maximum aggregate window allowance at the default final-body ceiling (64 MiB).
const DECODER_WINDOW_BUDGET_LOG: u32 = 26;

/// Preserve compatibility with ordinary Zstandard encoder windows (8 MiB).
const ZSTD_DECODER_MIN_WINDOW_LOG: u32 = 23;

/// Brotli's standard-format maximum decoder window (16 MiB).
const BROTLI_DECODER_MAX_WINDOW_LOG: u32 = 24;

/// Metered decode work performed between cooperative reactor yields (256 KiB).
///
/// The decode loop yields after at least this much combined final-output and
/// budget-metered intermediate work, bounding how long one response decode can
/// run before unrelated tasks on the same reactor get to make progress.
pub(crate) const DECODE_WORK_SLICE_BYTES: usize = 256 * 1024;

/// Aggregate decoder-window allowance shared by every concurrently in-flight
/// response decode on one reactor thread (256 MiB).
///
/// Each decode reserves its worst-case Brotli and Zstandard window bytes from
/// this per-thread ledger before allocating any codec state and releases the
/// reservation when the decode finishes. At most four worst-case (64 MiB)
/// per-response window schedules can therefore coexist; chains that allocate
/// no sliding-window state (identity or gzip-only, whose DEFLATE window is a
/// fixed 32 KiB) reserve nothing and are never rejected by this ledger.
pub const DECODER_WINDOW_AGGREGATE_BUDGET: usize = 1 << 28;

// The per-layer minimum must fit inside the advertised aggregate allowance.
const _: () = assert!(
    MAX_CONTENT_ENCODING_LAYERS
        <= 1usize << (DECODER_WINDOW_BUDGET_LOG - ZSTD_DECODER_MIN_WINDOW_LOG)
);
const _: () = assert!(
    MAX_CONTENT_ENCODING_LAYERS * (1usize << BROTLI_DECODER_MAX_WINDOW_LOG)
        <= 1usize << DECODER_WINDOW_BUDGET_LOG
);
// One response's worst-case window schedule must fit in the shared ledger.
const _: () = assert!(1usize << DECODER_WINDOW_BUDGET_LOG <= DECODER_WINDOW_AGGREGATE_BUDGET);

thread_local! {
    /// Remaining aggregate decoder-window bytes for this reactor thread.
    ///
    /// `thread_local` matches the reactor's thread-per-core model: every task
    /// that can interleave with a decode runs on the same thread, so the
    /// ledger needs no synchronization and its reservations cannot race.
    static WINDOW_WAITERS: Cell<usize> = const { Cell::new(0) };
    static DECODER_WINDOW_LEDGER: Cell<usize> = const { Cell::new(DECODER_WINDOW_AGGREGATE_BUDGET) };
}

/// RAII reservation of aggregate decoder-window bytes.
///
/// Dropping the reservation (on success and on every error path) returns the
/// bytes to the thread's ledger.
#[derive(Debug)]
struct DecoderWindowReservation {
    bytes: usize,
}

impl DecoderWindowReservation {
    async fn reserve(brotli: usize, zstd: usize, log: u32) -> Result<Self, HttpError> {
        let error = match Self::try_reserve(brotli, zstd, log) {
            Ok(reservation) => return Ok(reservation),
            Err(error) => error,
        };
        // Reservation holders do only CPU work and yield between slices.
        // They never wait for I/O or another reservation while holding one.
        if !Reactor::has_local_instance() || WINDOW_WAITERS.get() >= 64 {
            return Err(error);
        }
        struct Waiting;
        impl Drop for Waiting {
            fn drop(&mut self) {
                WINDOW_WAITERS.set(WINDOW_WAITERS.get() - 1);
            }
        }
        WINDOW_WAITERS.set(WINDOW_WAITERS.get() + 1);
        let _waiting = Waiting;
        loop {
            cooperative_yield().await;
            if let Ok(reservation) = Self::try_reserve(brotli, zstd, log) {
                return Ok(reservation);
            }
        }
    }

    /// Reserve the worst-case window bytes for one response's coding chain.
    ///
    /// Must be called before any codec state is allocated so an exhausted
    /// ledger rejects the decode without materializing decoder windows.
    fn try_reserve(
        brotli_layers: usize,
        zstd_layers: usize,
        zstd_window_log: u32,
    ) -> Result<Self, HttpError> {
        let bytes = (1usize << BROTLI_DECODER_MAX_WINDOW_LOG)
            .saturating_mul(brotli_layers)
            .saturating_add((1usize << zstd_window_log).saturating_mul(zstd_layers));
        DECODER_WINDOW_LEDGER.with(|ledger| {
            let available = ledger.get();
            if bytes > available {
                return Err(HttpError::ContentDecodingWindowBudgetExhausted {
                    limit: DECODER_WINDOW_AGGREGATE_BUDGET,
                });
            }
            ledger.set(available - bytes);
            Ok(Self { bytes })
        })
    }
}

impl Drop for DecoderWindowReservation {
    fn drop(&mut self) {
        DECODER_WINDOW_LEDGER.with(|ledger| {
            let restored = ledger.get().saturating_add(self.bytes);
            debug_assert!(
                restored <= DECODER_WINDOW_AGGREGATE_BUDGET,
                "decoder-window ledger release exceeded the aggregate budget"
            );
            ledger.set(restored.min(DECODER_WINDOW_AGGREGATE_BUDGET));
        });
    }
}

/// Range offsets index the selected representation. Prefer identity unless
/// the caller explicitly chose how to negotiate that representation.
pub(crate) fn implicit_accept_encoding(headers: &http::HeaderMap) -> Option<&'static str> {
    if headers.contains_key(http::header::ACCEPT_ENCODING) {
        None
    } else if headers.contains_key(http::header::RANGE) {
        Some("identity")
    } else {
        Some(DEFAULT_ACCEPT_ENCODING)
    }
}

pub(crate) fn ensure_accept_encoding(headers: &mut http::HeaderMap) {
    if let Some(value) = implicit_accept_encoding(headers) {
        headers.insert(
            http::header::ACCEPT_ENCODING,
            http::HeaderValue::from_static(value),
        );
    }
}

/// Decode and normalize a buffered response body for its originating request.
///
/// Body-bearing responses always leave this helper with representation
/// framing: wire `Transfer-Encoding` and `Trailer` fields are removed and
/// `Content-Length` is set to the buffered body length, even when no
/// `Content-Encoding` was present. Body-forbidden responses retain their
/// descriptive metadata unchanged.
///
/// Partial Content preserves the original representation and range metadata.
/// Decoding yields between work slices on a reactor and runs synchronously
/// on other executors. The response is mutated only after the whole
/// body decoded successfully; every error leaves it untouched.
pub(crate) async fn decode_response_body_for_request(
    response: &mut http::Response<Vec<u8>>,
    request_method: Option<&http::Method>,
    max_decoded_body_size: usize,
) -> Result<(), HttpError> {
    // Byte ranges index the encoded representation (RFC 9110 section 14.1.2).
    // A slice may not be independently decodable. Even if it is, decoding it
    // would invalidate Content-Range. Keep multipart ranges intact as well.
    if response_must_not_have_body(response, request_method) {
        return Ok(());
    }

    let preserve_ranges = response.status() == http::StatusCode::PARTIAL_CONTENT;
    let mut encodings = Vec::new();
    if !preserve_ranges {
        for value in response.headers().get_all(http::header::CONTENT_ENCODING) {
            let value = value.to_str().map_err(|error| {
                HttpError::ContentDecoding(ContentDecodingError::InvalidMetadata(format!(
                    "content-encoding: {error}"
                )))
            })?;
            for encoding in value.split(',').map(str::trim) {
                if encoding.is_empty() || encoding.eq_ignore_ascii_case("identity") {
                    continue;
                }
                if encodings.len() == MAX_CONTENT_ENCODING_LAYERS {
                    return Err(excessive_content_encoding_depth());
                }
                encodings.push(encoding.to_ascii_lowercase());
            }
        }
    }
    let decoded_body = if encodings.is_empty() {
        None
    } else {
        Some(decode_body_chain(&encodings, response.body(), max_decoded_body_size).await?)
    };
    let final_body_len = decoded_body
        .as_ref()
        .map_or_else(|| response.body().len(), Vec::len);
    let body_len = http::HeaderValue::from_str(&final_body_len.to_string()).map_err(|error| {
        HttpError::ContentDecoding(ContentDecodingError::InvalidMetadata(format!(
            "content-length: {error}"
        )))
    })?;

    if let Some(body) = decoded_body {
        *response.body_mut() = body;
    }
    if !preserve_ranges {
        response
            .headers_mut()
            .remove(http::header::CONTENT_ENCODING);
    }
    response.headers_mut().remove(http::header::CONTENT_LENGTH);
    response
        .headers_mut()
        .remove(http::header::TRANSFER_ENCODING);
    response.headers_mut().remove(http::header::TRAILER);
    response
        .headers_mut()
        .insert(http::header::CONTENT_LENGTH, body_len);
    Ok(())
}

fn response_must_not_have_body(
    response: &http::Response<Vec<u8>>,
    request_method: Option<&http::Method>,
) -> bool {
    if matches!(request_method, Some(method) if *method == http::Method::HEAD) {
        return true;
    }

    crate::response_status_forbids_content(response.status())
}

async fn decode_body_chain(
    encodings: &[String],
    body: &[u8],
    max_decoded_body_size: usize,
) -> Result<Vec<u8>, HttpError> {
    if encodings.len() > MAX_CONTENT_ENCODING_LAYERS {
        return Err(excessive_content_encoding_depth());
    }

    // Validate the public error classification before the body-size budget can
    // reject the same response. Unsupported codings are metadata failures
    // regardless of how many raw bytes accompany them.
    let mut brotli_layers = 0;
    let mut zstd_layers = 0;
    for encoding in encodings {
        match encoding.as_str() {
            "gzip" => {}
            "br" => brotli_layers += 1,
            "zstd" => zstd_layers += 1,
            other => {
                return Err(HttpError::ContentDecoding(
                    ContentDecodingError::UnsupportedEncoding(other.to_owned()),
                ));
            }
        }
    }

    let cumulative_limit = cumulative_decoding_limit(max_decoded_body_size);
    let budget = DecodeBudget::new(cumulative_limit);
    budget.charge_raw_input(body.len())?;
    let zstd_window_log = zstd_window_log_max(max_decoded_body_size, brotli_layers, zstd_layers)?;
    // Reserve the chain's worst-case window bytes from the per-thread
    // aggregate ledger before any codec state exists. Declared before the
    // reader chain so the decoders drop (and their windows are freed) before
    // the reservation is returned to the ledger.
    let _window_reservation =
        DecoderWindowReservation::reserve(brotli_layers, zstd_layers, zstd_window_log).await?;
    let slice = WorkSlice::new();
    let mut reader: Box<dyn Read + '_> = Box::new(slice.reader(Cursor::new(body)));

    for encoding in encodings.iter().rev() {
        let layer: Box<dyn Read + '_> = match encoding.as_str() {
            "gzip" => Box::new(BudgetedReader::new(
                CodingReader::new(
                    flate2::read::MultiGzDecoder::new(reader),
                    ContentCoding::Gzip,
                ),
                budget.clone(),
            )),
            "br" => Box::new(BudgetedReader::new(
                CodingReader::new(BrotliPolicyDecoder::new(reader), ContentCoding::Brotli),
                budget.clone(),
            )),
            "zstd" => {
                let decoder = ZstdPolicyDecoder::new(zstd_window_log)?;
                let input = BufReader::with_capacity(zstd::zstd_safe::DCtx::in_size(), reader);
                Box::new(BudgetedReader::new(
                    zstd::stream::zio::Reader::new(input, decoder),
                    budget.clone(),
                ))
            }
            other => {
                return Err(HttpError::ContentDecoding(
                    ContentDecodingError::UnsupportedEncoding(other.to_owned()),
                ))
            }
        };
        reader = Box::new(slice.reader(layer));
    }

    read_body_in_slices(reader, max_decoded_body_size, Some(&budget), &slice).await
}

fn excessive_content_encoding_depth() -> HttpError {
    HttpError::TooManyContentEncodingLayers {
        limit: MAX_CONTENT_ENCODING_LAYERS,
    }
}

fn cumulative_decoding_limit(max_decoded_body_size: usize) -> usize {
    max_decoded_body_size
        .saturating_mul(MAX_CONTENT_ENCODING_LAYERS.saturating_add(1))
        .saturating_add(max_decoded_body_size / STACKED_ENCODING_OVERHEAD_DIVISOR)
        .saturating_add(STACKED_ENCODING_OVERHEAD_ALLOWANCE)
}

fn zstd_window_log_max(
    max_decoded_body_size: usize,
    brotli_layers: usize,
    zstd_layers: usize,
) -> Result<u32, HttpError> {
    if brotli_layers.saturating_add(zstd_layers) > MAX_CONTENT_ENCODING_LAYERS {
        return Err(excessive_content_encoding_depth());
    }
    if zstd_layers == 0 {
        return Ok(DECODER_WINDOW_BUDGET_LOG);
    }

    let maximum_aggregate_bytes = 1usize << DECODER_WINDOW_BUDGET_LOG;
    let brotli_bytes = (1usize << BROTLI_DECODER_MAX_WINDOW_LOG).saturating_mul(brotli_layers);
    let minimum_zstd_bytes = (1usize << ZSTD_DECODER_MIN_WINDOW_LOG).saturating_mul(zstd_layers);
    let minimum_aggregate_bytes = brotli_bytes.saturating_add(minimum_zstd_bytes);
    let aggregate_bytes = max_decoded_body_size
        .min(maximum_aggregate_bytes)
        .max(minimum_aggregate_bytes);
    let per_layer_bytes = aggregate_bytes.saturating_sub(brotli_bytes) / zstd_layers;
    debug_assert!(
        per_layer_bytes > 0,
        "the zstd interoperability floor must reserve at least one byte per layer"
    );
    Ok(per_layer_bytes
        .max(1)
        .ilog2()
        .clamp(ZSTD_DECODER_MIN_WINDOW_LOG, DECODER_WINDOW_BUDGET_LOG))
}

fn validate_brotli_window_prefix(input: &[u8]) -> io::Result<()> {
    let Some(&first_byte) = input.first() else {
        return Ok(());
    };

    // Brotli's WBITS prefix is LSB-first and fits in the first byte. This
    // mirrors DecodeWindowBits in brotli-decompressor 5.x (verified unchanged
    // from 4.x during the 5.0.3 upgrade review) so the declared ring size is
    // rejected before StandardAlloc performs its infallible allocation.
    let mut bits = u32::from(first_byte);
    if bits & 1 == 0 {
        return Ok(());
    }
    bits >>= 1;
    let first_selector = bits & 0b111;
    if first_selector != 0 {
        return Ok(());
    }
    bits >>= 3;
    let second_selector = bits & 0b111;
    // The non-standard extension marker is seven bits followed by a required
    // zero bit. A one in that eighth position is malformed Brotli, not a valid
    // extension that this policy merely declines to support.
    if second_selector == 1 && first_byte & 0x80 == 0 {
        return Err(io::Error::other(UnsupportedCodingExtension {
            encoding: ContentCoding::Brotli,
            extension: "large-window",
        }));
    }
    Ok(())
}

type BrotliAllocator = brotli_decompressor::reader::StandardAlloc;

struct BrotliPolicyDecoder<R> {
    inner: R,
    state: brotli_decompressor::BrotliState<BrotliAllocator, BrotliAllocator, BrotliAllocator>,
    input: [u8; 4 * 1024],
    input_offset: usize,
    available_in: usize,
    total_out: usize,
    input_eof: bool,
    finished: bool,
    window_checked: bool,
}

impl<R> BrotliPolicyDecoder<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            // The strict constructor rejects Brotli's non-standard large-window
            // extension and therefore enforces the documented 16 MiB window.
            state: brotli_decompressor::BrotliState::new_strict(
                BrotliAllocator::default(),
                BrotliAllocator::default(),
                BrotliAllocator::default(),
            ),
            input: [0; 4 * 1024],
            input_offset: 0,
            available_in: 0,
            total_out: 0,
            input_eof: false,
            finished: false,
            window_checked: false,
        }
    }
}

impl<R: Read> Read for BrotliPolicyDecoder<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        loop {
            if self.finished {
                let mut trailing = [0u8; 1];
                return if read_retry_interrupted(&mut self.inner, &mut trailing)? == 0 {
                    Ok(0)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "trailing bytes after Brotli stream",
                    ))
                };
            }
            if self.available_in == 0 && !self.input_eof {
                self.input_offset = 0;
                self.available_in = read_retry_interrupted(&mut self.inner, &mut self.input)?;
                self.input_eof = self.available_in == 0;
            }
            if !self.window_checked && self.available_in != 0 {
                validate_brotli_window_prefix(
                    &self.input[self.input_offset..self.input_offset + self.available_in],
                )?;
                self.window_checked = true;
            }

            let input_offset_before = self.input_offset;
            let available_in_before = self.available_in;
            let mut available_out = output.len();
            let mut output_offset = 0;
            let result = brotli_decompressor::BrotliDecompressStream(
                &mut self.available_in,
                &mut self.input_offset,
                &self.input,
                &mut available_out,
                &mut output_offset,
                output,
                &mut self.total_out,
                &mut self.state,
            );

            match result {
                brotli_decompressor::BrotliResult::ResultSuccess => {
                    if self.available_in != 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "trailing bytes after Brotli stream",
                        ));
                    }
                    self.finished = true;
                    if output_offset > 0 {
                        return Ok(output_offset);
                    }
                }
                brotli_decompressor::BrotliResult::NeedsMoreOutput => {
                    if output_offset == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Brotli decoder requested output space without producing data",
                        ));
                    }
                    return Ok(output_offset);
                }
                brotli_decompressor::BrotliResult::NeedsMoreInput if output_offset != 0 => {
                    return Ok(output_offset);
                }
                brotli_decompressor::BrotliResult::NeedsMoreInput if self.input_eof => {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                brotli_decompressor::BrotliResult::NeedsMoreInput => {
                    if self.input_offset == input_offset_before
                        && self.available_in == available_in_before
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Brotli decoder requested input without consuming buffered data",
                        ));
                    }
                }
                brotli_decompressor::BrotliResult::ResultFailure => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid Brotli stream",
                    ));
                }
            }
        }
    }
}

struct ZstdPolicyDecoder {
    context: zstd::zstd_safe::DCtx<'static>,
    max_window_log: u32,
}

impl ZstdPolicyDecoder {
    fn new(max_window_log: u32) -> Result<Self, HttpError> {
        let mut context = zstd::zstd_safe::DCtx::create();
        context
            .init()
            .map_err(|code| zstd_configuration_error("initialize zstd decoder", code))?;
        context
            .set_parameter(zstd::zstd_safe::DParameter::WindowLogMax(max_window_log))
            .map_err(|code| zstd_configuration_error("configure zstd decoder window", code))?;
        Ok(Self {
            context,
            max_window_log,
        })
    }
}

fn zstd_configuration_error(operation: &str, code: usize) -> HttpError {
    HttpError::ContentDecoding(ContentDecodingError::Decoder {
        encoding: ContentCoding::Zstandard,
        source: io::Error::other(format!(
            "{operation}: {}",
            zstd::zstd_safe::get_error_name(code)
        )),
    })
}

fn zstd_decode_error(code: usize, max_window_log: u32) -> io::Error {
    // zstd-safe exposes errors as the negated numeric ZSTD_ErrorCode cast to
    // usize. Compare that raw representation directly so an FFI call cannot
    // materialize an unknown C error number as an invalid Rust enum value.
    let window_too_large = 0usize.wrapping_sub(
        zstd::zstd_safe::zstd_sys::ZSTD_ErrorCode::ZSTD_error_frameParameter_windowTooLarge
            as usize,
    );
    if code == window_too_large {
        io::Error::other(DecoderWindowPolicyExceeded {
            encoding: ContentCoding::Zstandard,
            max_window_log,
        })
    } else {
        io::Error::new(
            io::ErrorKind::InvalidData,
            CodingDecodeError {
                encoding: ContentCoding::Zstandard,
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    zstd::zstd_safe::get_error_name(code).to_owned(),
                ),
            },
        )
    }
}

impl zstd::stream::raw::Operation for ZstdPolicyDecoder {
    fn run<C: zstd::zstd_safe::WriteBuf + ?Sized>(
        &mut self,
        input: &mut zstd::stream::raw::InBuffer<'_>,
        output: &mut zstd::stream::raw::OutBuffer<'_, C>,
    ) -> io::Result<usize> {
        self.context
            .decompress_stream(output, input)
            .map_err(|code| zstd_decode_error(code, self.max_window_log))
    }

    fn reinit(&mut self) -> io::Result<()> {
        // Security invariant: SessionOnly begins the next concatenated frame
        // without resetting WindowLogMax. SessionAndParameters would silently
        // remove the decoder-window policy after the first frame.
        self.context
            .reset(zstd::zstd_safe::ResetDirective::SessionOnly)
            .map(|_| ())
            .map_err(|code| zstd_decode_error(code, self.max_window_log))
    }

    fn finish<C: zstd::zstd_safe::WriteBuf + ?Sized>(
        &mut self,
        _output: &mut zstd::stream::raw::OutBuffer<'_, C>,
        finished_frame: bool,
    ) -> io::Result<usize> {
        if finished_frame {
            Ok(0)
        } else {
            Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                CodingDecodeError {
                    encoding: ContentCoding::Zstandard,
                    source: io::Error::from(io::ErrorKind::UnexpectedEof),
                },
            ))
        }
    }
}

#[derive(Debug)]
struct CodingDecodeError {
    encoding: ContentCoding,
    source: io::Error,
}

impl fmt::Display for CodingDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.source, f)
    }
}

impl Error for CodingDecodeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.source)
    }
}

struct CodingReader<R> {
    inner: R,
    encoding: ContentCoding,
}

impl<R> CodingReader<R> {
    fn new(inner: R, encoding: ContentCoding) -> Self {
        Self { inner, encoding }
    }
}

impl<R: Read> Read for CodingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf).map_err(|source| {
            if coding_decode_error(&source).is_some() {
                // Preserve the codec closest to the actual failure when an
                // inner decoder error bubbles through a stacked chain.
                source
            } else {
                io::Error::new(
                    source.kind(),
                    CodingDecodeError {
                        encoding: self.encoding,
                        source,
                    },
                )
            }
        })
    }
}

#[derive(Clone)]
struct DecodeBudget {
    // Rc<Cell<_>> deliberately encodes the reactor's thread-per-core model:
    // the complete reader chain is created, consumed, and dropped by one
    // `!Send` reactor task. The decode future retains it across cooperative
    // yields, which never move the task off its thread, so no synchronization
    // is required.
    remaining: Rc<Cell<usize>>,
    exceeded: Rc<Cell<bool>>,
    limit: usize,
}

impl DecodeBudget {
    fn new(limit: usize) -> Self {
        Self {
            remaining: Rc::new(Cell::new(limit)),
            exceeded: Rc::new(Cell::new(false)),
            limit,
        }
    }

    fn charge_raw_input(&self, bytes: usize) -> Result<(), HttpError> {
        let remaining = self.remaining.get();
        if bytes > remaining {
            self.remaining.set(0);
            self.exceeded.set(true);
            Err(HttpError::ContentDecodingBudgetExceeded { limit: self.limit })
        } else {
            self.remaining.set(remaining - bytes);
            Ok(())
        }
    }
}

#[derive(Debug)]
struct DecodeBudgetExceeded {
    limit: usize,
}

impl fmt::Display for DecodeBudgetExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cumulative content-decoding budget exceeds {} bytes",
            self.limit
        )
    }
}

impl Error for DecodeBudgetExceeded {}

#[derive(Debug)]
struct DecoderWindowPolicyExceeded {
    encoding: ContentCoding,
    max_window_log: u32,
}

impl fmt::Display for DecoderWindowPolicyExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} decoder window exceeds 2^{} bytes",
            self.encoding, self.max_window_log
        )
    }
}

impl Error for DecoderWindowPolicyExceeded {}

#[derive(Debug)]
struct UnsupportedCodingExtension {
    encoding: ContentCoding,
    extension: &'static str,
}

impl fmt::Display for UnsupportedCodingExtension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unsupported {} extension: {}",
            self.encoding, self.extension
        )
    }
}

impl Error for UnsupportedCodingExtension {}

struct BudgetedReader<R> {
    inner: R,
    budget: DecodeBudget,
}

impl<R> BudgetedReader<R> {
    fn new(inner: R, budget: DecodeBudget) -> Self {
        Self { inner, budget }
    }
}

impl<R: Read> Read for BudgetedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        let remaining = self.budget.remaining.get();
        if remaining == 0 {
            let mut excess = [0u8; 1];
            return match read_retry_interrupted(&mut self.inner, &mut excess)? {
                0 => Ok(0),
                _ => {
                    self.budget.exceeded.set(true);
                    Err(std::io::Error::other(DecodeBudgetExceeded {
                        limit: self.budget.limit,
                    }))
                }
            };
        }

        let read_len = buf.len().min(remaining);
        let read = read_retry_interrupted(&mut self.inner, &mut buf[..read_len])?;
        let remaining_after_inner = self.budget.remaining.get();
        if read > remaining_after_inner {
            self.budget.remaining.set(0);
            self.budget.exceeded.set(true);
            return Err(std::io::Error::other(DecodeBudgetExceeded {
                limit: self.budget.limit,
            }));
        }
        self.budget.remaining.set(remaining_after_inner - read);
        Ok(read)
    }
}

// Each reader can pause before consuming more raw or intermediate bytes.
// WouldBlock propagates through the streaming codecs with their state intact.
struct WorkSlice(Cell<usize>);

impl WorkSlice {
    fn new() -> Self {
        Self(Cell::new(DECODE_WORK_SLICE_BYTES))
    }

    fn reader<R: Read>(&self, inner: R) -> SliceReader<'_, R> {
        SliceReader { inner, slice: self }
    }
}

struct SliceReader<'a, R> {
    inner: R,
    slice: &'a WorkSlice,
}

impl<R: Read> Read for SliceReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let allowed = buf.len().min(self.slice.0.get());
        if allowed == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let n = self.inner.read(&mut buf[..allowed])?;
        // Inner layers may already have charged this slice during the read.
        self.slice.0.set(self.slice.0.get().saturating_sub(n));
        Ok(n)
    }
}

#[cfg(test)]
async fn read_decoded_body(
    decoder: impl Read,
    max: usize,
    budget: Option<&DecodeBudget>,
) -> Result<Vec<u8>, HttpError> {
    let slice = WorkSlice::new();
    read_body_in_slices(slice.reader(decoder), max, budget, &slice).await
}

async fn read_body_in_slices(
    mut decoder: impl Read,
    max_decoded_body_size: usize,
    budget: Option<&DecodeBudget>,
    slice: &WorkSlice,
) -> Result<Vec<u8>, HttpError> {
    let mut decoded = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let remaining = max_decoded_body_size - decoded.len();
        // Probe for EOF even when exactly at the public ceiling.
        let len = remaining.clamp(1, chunk.len());
        match read_retry_interrupted(&mut decoder, &mut chunk[..len]) {
            Ok(0) => {
                ensure_budget_not_exceeded(budget)?;
                return Ok(decoded);
            }
            Ok(_) if remaining == 0 => {
                return Err(HttpError::DecodedBodyTooLarge {
                    limit: max_decoded_body_size,
                })
            }
            Ok(n) => {
                reserve_decoded_capacity(&mut decoded, n, max_decoded_body_size)?;
                decoded.extend_from_slice(&chunk[..n]);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock && slice.0.get() == 0 => {
                if Reactor::has_local_instance() {
                    cooperative_yield().await;
                }
                slice.0.set(DECODE_WORK_SLICE_BYTES);
            }
            Err(error) => return Err(map_decode_error(error, budget)),
        }
    }
}

fn reserve_decoded_capacity(
    decoded: &mut Vec<u8>,
    additional: usize,
    max_decoded_body_size: usize,
) -> Result<(), HttpError> {
    let required = decoded.len().checked_add(additional).ok_or_else(|| {
        HttpError::ContentDecoding(ContentDecodingError::Resource(io::Error::other(
            "decoded body capacity overflow",
        )))
    })?;
    if required <= decoded.capacity() {
        return Ok(());
    }

    // Grow geometrically to retain Vec's amortized-linear behavior, but clamp
    // the requested capacity to the public final-body ceiling.
    let target = decoded
        .capacity()
        .max(1)
        .saturating_mul(2)
        .max(required)
        .min(max_decoded_body_size);
    decoded
        .try_reserve_exact(target.saturating_sub(decoded.len()))
        .map_err(|error| {
            HttpError::ContentDecoding(ContentDecodingError::Resource(io::Error::other(error)))
        })
}

fn read_retry_interrupted(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn map_decode_error(error: std::io::Error, budget: Option<&DecodeBudget>) -> HttpError {
    if let Some(limit) = budget
        .filter(|budget| budget.exceeded.get())
        .map(|budget| budget.limit)
        .or_else(|| decode_budget_limit(&error))
    {
        HttpError::ContentDecodingBudgetExceeded { limit }
    } else if let Some(policy) = decoder_window_policy(&error) {
        HttpError::ContentDecodingWindowTooLarge {
            encoding: policy.encoding,
            max_window_log: policy.max_window_log,
        }
    } else if let Some(extension) = unsupported_coding_extension(&error) {
        HttpError::ContentDecoding(ContentDecodingError::UnsupportedExtension {
            encoding: extension.encoding,
            extension: extension.extension.to_owned(),
        })
    } else {
        let encoding = coding_decode_error(&error).map(|error| error.encoding);
        HttpError::ContentDecoding(match encoding {
            Some(encoding) => ContentDecodingError::Decoder {
                encoding,
                source: error,
            },
            None => ContentDecodingError::Other(error),
        })
    }
}

fn coding_decode_error<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a CodingDecodeError> {
    if let Some(coding) = error.downcast_ref::<CodingDecodeError>() {
        return Some(coding);
    }
    if let Some(io_error) = error.downcast_ref::<io::Error>() {
        if let Some(inner) = io_error.get_ref() {
            if let Some(coding) = coding_decode_error(inner) {
                return Some(coding);
            }
        }
    }
    error.source().and_then(coding_decode_error)
}

fn decoder_window_policy<'a>(
    error: &'a (dyn Error + 'static),
) -> Option<&'a DecoderWindowPolicyExceeded> {
    if let Some(policy) = error.downcast_ref::<DecoderWindowPolicyExceeded>() {
        return Some(policy);
    }
    if let Some(io_error) = error.downcast_ref::<io::Error>() {
        if let Some(inner) = io_error.get_ref() {
            if let Some(policy) = decoder_window_policy(inner) {
                return Some(policy);
            }
        }
    }
    error.source().and_then(decoder_window_policy)
}

fn unsupported_coding_extension<'a>(
    error: &'a (dyn Error + 'static),
) -> Option<&'a UnsupportedCodingExtension> {
    if let Some(extension) = error.downcast_ref::<UnsupportedCodingExtension>() {
        return Some(extension);
    }
    if let Some(io_error) = error.downcast_ref::<io::Error>() {
        if let Some(inner) = io_error.get_ref() {
            if let Some(extension) = unsupported_coding_extension(inner) {
                return Some(extension);
            }
        }
    }
    error.source().and_then(unsupported_coding_extension)
}

fn ensure_budget_not_exceeded(budget: Option<&DecodeBudget>) -> Result<(), HttpError> {
    if let Some(budget) = budget.filter(|budget| budget.exceeded.get()) {
        Err(HttpError::ContentDecodingBudgetExceeded {
            limit: budget.limit,
        })
    } else {
        Ok(())
    }
}

fn decode_budget_limit(error: &(dyn Error + 'static)) -> Option<usize> {
    if let Some(exceeded) = error.downcast_ref::<DecodeBudgetExceeded>() {
        return Some(exceeded.limit);
    }
    if let Some(io_error) = error.downcast_ref::<io::Error>() {
        if let Some(inner) = io_error.get_ref() {
            if let Some(limit) = decode_budget_limit(inner) {
                return Some(limit);
            }
        }
    }
    error.source().and_then(decode_budget_limit)
}

/// Fuzzing-only entry point for VERIFICATION V2
/// (`fuzz/fuzz_targets/content_decode.rs`); not part of the public API.
///
/// Input layout: one option byte (low three bits: coding-token count, which
/// may deliberately exceed the three-layer policy; bit 3: send each token as
/// its own repeated `Content-Encoding` field line), two big-endian bytes of
/// final-size ceiling in 16-byte pages (covering zero, exact-limit, and
/// over-limit ceilings), `count` token-selector bytes, then the wire body.
///
/// The decode runs on a dedicated reactor (production decoding is
/// cooperative) and asserts the externally observable HT-3 bounds:
///
/// - a successful decode never exceeds the final-size ceiling and normalizes
///   representation framing;
/// - every failure leaves the response byte-identical (no mutation on error);
/// - more than three non-identity layers always fail;
/// - the per-thread aggregate decoder-window ledger is balanced afterwards,
///   proving every reservation was released.
#[doc(hidden)]
#[cfg(any(test, feature = "fuzz-support"))]
pub fn fuzz_decode_response_input(data: &[u8]) {
    let Some((&options, rest)) = data.split_first() else {
        return;
    };
    let token_count = usize::from(options & 0b111);
    let split_fields = options & 0b1000 != 0;
    let (ceiling_bytes, rest) = match rest.split_first_chunk::<2>() {
        Some(parts) => parts,
        None => return,
    };
    let max_decoded_body_size = usize::from(u16::from_be_bytes(*ceiling_bytes)) * 16;
    if rest.len() < token_count {
        return;
    }
    let (token_selectors, body) = rest.split_at(token_count);
    let tokens: Vec<&str> = token_selectors
        .iter()
        .map(|selector| match selector % 6 {
            0 => "gzip",
            1 => "br",
            2 => "zstd",
            3 => "identity",
            // Case-insensitive token matching is part of the grammar.
            4 => "GZip",
            _ => "unsupported-token",
        })
        .collect();
    let field_values: Vec<String> = if split_fields {
        tokens.iter().map(|token| (*token).to_string()).collect()
    } else if tokens.is_empty() {
        Vec::new()
    } else {
        vec![tokens.join(", ")]
    };
    let non_identity_layers = tokens
        .iter()
        .filter(|token| !token.eq_ignore_ascii_case("identity"))
        .count();

    let mut builder = http::Response::builder().status(http::StatusCode::OK);
    for value in &field_values {
        builder = builder.header(http::header::CONTENT_ENCODING, value.as_str());
    }
    let response = builder
        .body(body.to_vec())
        .expect("fuzz tokens are valid header values");
    let body_snapshot = response.body().clone();
    let headers_snapshot = response.headers().clone();

    let outcome = Rc::new(Cell::new(None));
    {
        let outcome = Rc::clone(&outcome);
        let reactor = starfish_reactor::reactor::Reactor::new();
        let future = async move {
            let mut response = response;
            let result =
                decode_response_body_for_request(&mut response, None, max_decoded_body_size).await;
            outcome.set(Some((response, result)));
        };
        // The completion future is deliberately unused: `run` drives the task
        // to completion before returning.
        let _completion = reactor.spawn(future);
        reactor.run();
    }
    let (response, result) = outcome.take().expect("decode task ran to completion");

    match &result {
        Ok(()) => {
            assert!(
                response.body().len() <= max_decoded_body_size || non_identity_layers == 0,
                "decoded body exceeded the configured ceiling"
            );
            assert!(
                !response
                    .headers()
                    .contains_key(http::header::CONTENT_ENCODING),
                "successful decode retained Content-Encoding"
            );
            assert!(
                non_identity_layers <= MAX_CONTENT_ENCODING_LAYERS,
                "an over-depth chain decoded successfully"
            );
        }
        Err(_) => {
            assert_eq!(
                response.body(),
                &body_snapshot,
                "failed decode mutated the response body"
            );
            assert_eq!(
                response.headers(),
                &headers_snapshot,
                "failed decode mutated the response headers"
            );
        }
    }
    DECODER_WINDOW_LEDGER.with(|ledger| {
        assert_eq!(
            ledger.get(),
            DECODER_WINDOW_AGGREGATE_BUDGET,
            "a decoder-window reservation leaked"
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Write};

    fn gzip(input: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(input).unwrap();
        encoder.finish().unwrap()
    }

    fn gzip_with_extra(input: &[u8], extra_len: usize) -> Vec<u8> {
        let mut encoder = flate2::GzBuilder::new()
            .extra(vec![0; extra_len])
            .write(Vec::new(), flate2::Compression::none());
        encoder.write_all(input).unwrap();
        encoder.finish().unwrap()
    }

    fn brotli(input: &[u8]) -> Vec<u8> {
        brotli_with_window(input, 22)
    }

    fn brotli_with_window(input: &[u8], window_log: i32) -> Vec<u8> {
        let params = brotli::enc::backward_references::BrotliEncoderParams {
            quality: 5,
            lgwin: window_log,
            ..Default::default()
        };
        let mut compressed = Vec::new();
        {
            let mut encoder = brotli::CompressorWriter::with_params(&mut compressed, 4096, &params);
            encoder.write_all(input).unwrap();
        }
        compressed
    }

    fn brotli_with_large_window(input: &[u8]) -> Vec<u8> {
        let params = brotli::enc::backward_references::BrotliEncoderParams {
            quality: 5,
            lgwin: 25,
            large_window: true,
            ..Default::default()
        };
        let mut compressed = Vec::new();
        {
            let mut encoder = brotli::CompressorWriter::with_params(&mut compressed, 4096, &params);
            encoder.write_all(input).unwrap();
        }
        compressed
    }

    fn zstd_with_window(input: &[u8], window_log: u32) -> Vec<u8> {
        let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
        encoder.window_log(window_log).unwrap();
        encoder.include_contentsize(false).unwrap();
        encoder.write_all(input).unwrap();
        encoder.finish().unwrap()
    }

    struct InterruptOnCall<R> {
        inner: R,
        calls: usize,
        interrupt_at: usize,
    }

    impl<R: Read> Read for InterruptOnCall<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.calls += 1;
            if self.calls == self.interrupt_at {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            self.inner.read(buf)
        }
    }

    fn response_with_encoding(encoding: &str, body: Vec<u8>) -> http::Response<Vec<u8>> {
        http::Response::builder()
            .status(http::StatusCode::OK)
            .header(http::header::CONTENT_ENCODING, encoding)
            .header(http::header::CONTENT_LENGTH, body.len().to_string())
            .body(body)
            .unwrap()
    }

    /// Drive the async production decode to completion on a dedicated reactor
    /// so the synchronous assertions below keep exercising it unchanged.
    ///
    /// This local definition deliberately shadows the glob-imported async
    /// `super::decode_response_body_for_request`.
    fn decode_response_body_for_request(
        response: &mut http::Response<Vec<u8>>,
        request_method: Option<&http::Method>,
        max_decoded_body_size: usize,
    ) -> Result<(), HttpError> {
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension as _;

        let request_method = request_method.cloned();
        let owned = std::mem::replace(response, http::Response::new(Vec::new()));
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            let mut owned = owned;
            let result = super::decode_response_body_for_request(
                &mut owned,
                request_method.as_ref(),
                max_decoded_body_size,
            )
            .await;
            (owned, result)
        });
        reactor.run();
        let (owned, result) = task.unwrap_result();
        *response = owned;
        result
    }

    /// Drive the async decoded-body reader on a dedicated reactor, shadowing
    /// the glob-imported async `super::read_decoded_body` for the synchronous
    /// assertions below. The cloned budget shares its `Rc` state with the
    /// caller's, so latched exhaustion remains observable.
    fn read_decoded_body(
        decoder: impl Read + 'static,
        max_decoded_body_size: usize,
        budget: Option<&DecodeBudget>,
    ) -> Result<Vec<u8>, HttpError> {
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension as _;

        let budget = budget.cloned();
        let reactor = starfish_reactor::reactor::Reactor::new();
        let task = reactor.spawn_with_result(async move {
            super::read_decoded_body(decoder, max_decoded_body_size, budget.as_ref()).await
        });
        reactor.run();
        task.unwrap_result()
    }

    fn assert_decoder_error(error: HttpError, expected: ContentCoding) {
        match error {
            HttpError::ContentDecoding(ContentDecodingError::Decoder { encoding, source }) => {
                assert_eq!(encoding, expected);
                assert!(source.source().is_some(), "decoder source chain was lost");
            }
            other => panic!("unexpected decoding result: {other:?}"),
        }
    }

    #[test]
    fn ensure_accept_encoding_is_idempotent() {
        let mut headers = http::HeaderMap::new();
        ensure_accept_encoding(&mut headers);
        ensure_accept_encoding(&mut headers);

        assert_eq!(
            headers
                .get(http::header::ACCEPT_ENCODING)
                .and_then(|value| value.to_str().ok()),
            Some(DEFAULT_ACCEPT_ENCODING)
        );
    }

    #[test]
    fn decode_gzip_response_body() {
        let mut response = response_with_encoding("gzip", gzip(b"hello gzip"));
        decode_response_body_for_request(&mut response, None, DEFAULT_MAX_DECODED_BODY_SIZE)
            .unwrap();

        assert_eq!(response.body(), b"hello gzip");
        assert!(response
            .headers()
            .get(http::header::CONTENT_ENCODING)
            .is_none());
    }

    #[test]
    fn zero_byte_gzip_wire_body_is_a_typed_truncation_error() {
        let mut response = response_with_encoding("gzip", Vec::new());

        let error =
            decode_response_body_for_request(&mut response, None, DEFAULT_MAX_DECODED_BODY_SIZE)
                .unwrap_err();

        assert_decoder_error(error, ContentCoding::Gzip);
        assert!(response.body().is_empty());
        assert_eq!(response.headers()[http::header::CONTENT_ENCODING], "gzip");
    }

    #[test]
    fn decoded_response_replaces_wire_framing_with_content_length() {
        let mut response = response_with_encoding("gzip", gzip(b"decoded framing"));
        response.headers_mut().insert(
            http::header::TRANSFER_ENCODING,
            http::HeaderValue::from_static("chunked"),
        );
        response.headers_mut().insert(
            http::header::TRAILER,
            http::HeaderValue::from_static("x-checksum"),
        );

        decode_response_body_for_request(&mut response, None, DEFAULT_MAX_DECODED_BODY_SIZE)
            .unwrap();

        assert_eq!(response.body(), b"decoded framing");
        assert!(!response
            .headers()
            .contains_key(http::header::TRANSFER_ENCODING));
        assert!(!response.headers().contains_key(http::header::TRAILER));
        assert_eq!(
            response
                .headers()
                .get(http::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some("15")
        );
    }

    #[test]
    fn unencoded_response_replaces_wire_framing_with_content_length() {
        let mut response = http::Response::builder()
            .header(http::header::TRANSFER_ENCODING, "chunked")
            .header(http::header::TRAILER, "x-checksum")
            .body(b"plain".to_vec())
            .unwrap();

        decode_response_body_for_request(
            &mut response,
            Some(&http::Method::GET),
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap();

        assert_eq!(response.body(), b"plain");
        assert_eq!(response.headers()[http::header::CONTENT_LENGTH], "5");
        assert!(!response
            .headers()
            .contains_key(http::header::TRANSFER_ENCODING));
        assert!(!response.headers().contains_key(http::header::TRAILER));
    }

    #[test]
    fn multi_member_gzip_decodes_every_member_alone_and_when_stacked() {
        let mut encoded = gzip(b"first member ");
        encoded.extend_from_slice(&gzip(b"second member"));
        let expected = b"first member second member";

        let mut direct = response_with_encoding("gzip", encoded.clone());
        decode_response_body_for_request(&mut direct, None, expected.len()).unwrap();
        assert_eq!(direct.body(), expected);

        let mut stacked = response_with_encoding("gzip, br", brotli(&encoded));
        decode_response_body_for_request(&mut stacked, None, expected.len()).unwrap();
        assert_eq!(stacked.body(), expected);
    }

    #[test]
    fn multi_member_gzip_rejects_trailing_garbage_and_combined_output_over_limit() {
        let mut with_trailing_garbage = gzip(b"valid member");
        with_trailing_garbage.extend_from_slice(b"not another gzip member");
        let mut malformed = response_with_encoding("gzip", with_trailing_garbage.clone());
        let error = decode_response_body_for_request(&mut malformed, None, 1024).unwrap_err();
        assert!(matches!(
            error,
            HttpError::ContentDecoding(ContentDecodingError::Decoder {
                encoding: ContentCoding::Gzip,
                ..
            })
        ));
        assert_eq!(malformed.body(), &with_trailing_garbage);

        let mut encoded = gzip(&vec![b'a'; 512]);
        encoded.extend_from_slice(&gzip(&vec![b'b'; 512]));
        let mut over_limit = response_with_encoding("gzip", encoded.clone());
        let error = decode_response_body_for_request(&mut over_limit, None, 1023).unwrap_err();
        assert!(matches!(
            error,
            HttpError::DecodedBodyTooLarge { limit: 1023 }
        ));
        assert_eq!(over_limit.body(), &encoded);
    }

    #[test]
    fn decode_brotli_response_body() {
        let mut response = response_with_encoding("br", brotli(b"hello brotli"));
        decode_response_body_for_request(&mut response, None, DEFAULT_MAX_DECODED_BODY_SIZE)
            .unwrap();

        assert_eq!(response.body(), b"hello brotli");
    }

    #[test]
    fn malformed_brotli_streams_retain_the_typed_cause() {
        let original = vec![b'b'; 16 * 1024];
        let mut encoded = brotli(&original);
        encoded.truncate(encoded.len() / 2);
        let mut response = response_with_encoding("br", encoded.clone());

        let error =
            decode_response_body_for_request(&mut response, None, original.len()).unwrap_err();

        assert_decoder_error(error, ContentCoding::Brotli);
        assert_eq!(response.body(), &encoded);

        let mut trailing = brotli(b"valid stream");
        trailing.extend_from_slice(b"not another brotli stream");
        let mut response = response_with_encoding("br", trailing.clone());
        let error = decode_response_body_for_request(&mut response, None, 1024).unwrap_err();
        assert_decoder_error(error, ContentCoding::Brotli);
        assert_eq!(response.body(), &trailing);
    }

    #[test]
    fn stacked_decoder_error_retains_the_innermost_codec_without_duplicate_prefixes() {
        let encoded = b"not a Brotli stream".to_vec();
        let mut response = response_with_encoding("gzip, br", encoded.clone());

        let error = decode_response_body_for_request(&mut response, None, 1024).unwrap_err();

        assert!(matches!(
            &error,
            HttpError::ContentDecoding(ContentDecodingError::Decoder {
                encoding: ContentCoding::Brotli,
                ..
            })
        ));
        let rendered = error.to_string();
        assert_eq!(rendered.matches("br decode failed").count(), 1);
        assert!(!rendered.contains("gzip decode failed"));
        assert_eq!(response.body(), &encoded);
    }

    #[test]
    fn brotli_large_window_extension_is_rejected() {
        let encoded = brotli_with_large_window(b"small body");
        let mut response = response_with_encoding("br", encoded.clone());

        let error = decode_response_body_for_request(&mut response, None, 1024).unwrap_err();

        assert!(matches!(
            error,
            HttpError::ContentDecoding(ContentDecodingError::UnsupportedExtension {
                encoding: ContentCoding::Brotli,
                ref extension,
            }) if extension == "large-window"
        ));
        assert_eq!(response.body(), &encoded);
    }

    #[test]
    fn brotli_prefix_policy_agrees_with_the_pinned_strict_decoder() {
        for first_byte in 0u8..=u8::MAX {
            let precheck = validate_brotli_window_prefix(&[first_byte]);
            let rejects_extension = precheck.as_ref().is_err_and(|error| {
                unsupported_coding_extension(error).is_some_and(|extension| {
                    extension.encoding == ContentCoding::Brotli
                        && extension.extension == "large-window"
                })
            });
            let expected_large_window_marker = first_byte & 1 != 0
                && (first_byte >> 1) & 0b111 == 0
                && (first_byte >> 4) & 0b111 == 1
                && first_byte & 0x80 == 0;
            assert_eq!(
                rejects_extension, expected_large_window_marker,
                "policy classification drifted for Brotli prefix {first_byte:#04x}"
            );
            if !rejects_extension {
                continue;
            }

            let mut state = brotli_decompressor::BrotliState::new_strict(
                BrotliAllocator::default(),
                BrotliAllocator::default(),
                BrotliAllocator::default(),
            );
            let input = [first_byte];
            let mut available_in = 1usize;
            let mut input_offset = 0usize;
            let mut output = [0u8; 1];
            let mut available_out = output.len();
            let mut output_offset = 0usize;
            let mut total_out = 0usize;
            let result = brotli_decompressor::BrotliDecompressStream(
                &mut available_in,
                &mut input_offset,
                &input,
                &mut available_out,
                &mut output_offset,
                &mut output,
                &mut total_out,
                &mut state,
            );
            assert!(
                matches!(result, brotli_decompressor::BrotliResult::ResultFailure),
                "strict pinned brotli-decompressor accepted extension prefix {first_byte:#04x}"
            );
        }
    }

    #[test]
    fn malformed_brotli_large_window_prefix_is_a_decoder_error() {
        let encoded = vec![0x91];
        let mut response = response_with_encoding("br", encoded.clone());

        let error = decode_response_body_for_request(&mut response, None, 1024).unwrap_err();

        assert_decoder_error(error, ContentCoding::Brotli);
        assert_eq!(response.body(), &encoded);
    }

    #[test]
    fn brotli_standard_maximum_window_is_accepted_at_a_small_output_limit() {
        let expanded = b"small response";
        let accepted_body = brotli_with_window(expanded, 24);
        let mut accepted = response_with_encoding("br", accepted_body);
        decode_response_body_for_request(&mut accepted, None, 1024).unwrap();
        assert_eq!(accepted.body(), expanded);
    }

    #[test]
    fn decode_zstd_response_body() {
        let mut response = response_with_encoding("zstd", zstd_with_window(b"hello zstd", 10));
        decode_response_body_for_request(&mut response, None, DEFAULT_MAX_DECODED_BODY_SIZE)
            .unwrap();

        assert_eq!(response.body(), b"hello zstd");
    }

    #[test]
    fn zstd_multiframe_and_corruption_paths_retain_the_typed_cause() {
        let mut multiframe = zstd_with_window(b"first frame ", 23);
        multiframe.extend_from_slice(&zstd_with_window(b"second frame", 23));
        let mut valid = response_with_encoding("zstd", multiframe);
        decode_response_body_for_request(&mut valid, None, 1024).unwrap();
        assert_eq!(valid.body(), b"first frame second frame");

        let mut policy_bypass = zstd_with_window(b"accepted first frame", 23);
        policy_bypass.extend_from_slice(&zstd_with_window(b"oversized second frame", 27));
        let mut response = response_with_encoding("zstd", policy_bypass.clone());
        let error = decode_response_body_for_request(&mut response, None, 1024).unwrap_err();
        assert!(matches!(
            error,
            HttpError::ContentDecodingWindowTooLarge {
                encoding: ContentCoding::Zstandard,
                max_window_log: ZSTD_DECODER_MIN_WINDOW_LOG,
            }
        ));
        assert_eq!(response.body(), &policy_bypass);

        let original = vec![b'z'; 16 * 1024];
        let mut truncated = zstd_with_window(&original, 23);
        truncated.truncate(truncated.len() / 2);
        let mut response = response_with_encoding("zstd", truncated.clone());
        let error =
            decode_response_body_for_request(&mut response, None, original.len()).unwrap_err();
        match error {
            HttpError::ContentDecoding(ContentDecodingError::Decoder { encoding, source }) => {
                assert_eq!(encoding, ContentCoding::Zstandard);
                assert_eq!(source.kind(), io::ErrorKind::UnexpectedEof);
            }
            other => panic!("unexpected decoding result: {other:?}"),
        }
        assert_eq!(response.body(), &truncated);

        let mut trailing = zstd_with_window(b"valid frame", 23);
        trailing.extend_from_slice(b"not another zstd frame");
        let mut response = response_with_encoding("zstd", trailing.clone());
        let error = decode_response_body_for_request(&mut response, None, 1024).unwrap_err();
        match error {
            HttpError::ContentDecoding(ContentDecodingError::Decoder { encoding, source }) => {
                assert_eq!(encoding, ContentCoding::Zstandard);
                assert_eq!(source.kind(), io::ErrorKind::InvalidData);
            }
            other => panic!("unexpected decoding result: {other:?}"),
        }
        assert_eq!(response.body(), &trailing);
    }

    #[test]
    fn decode_skips_head_responses_without_body() {
        let mut response = response_with_encoding("gzip", Vec::new());
        decode_response_body_for_request(
            &mut response,
            Some(&http::Method::HEAD),
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap();

        assert!(response.body().is_empty());
        assert_eq!(
            response
                .headers()
                .get(http::header::CONTENT_ENCODING)
                .and_then(|value| value.to_str().ok()),
            Some("gzip")
        );
    }

    #[test]
    fn decode_skips_not_modified_responses_without_body() {
        let mut response = http::Response::builder()
            .status(http::StatusCode::NOT_MODIFIED)
            .header(http::header::CONTENT_ENCODING, "gzip")
            .body(Vec::new())
            .unwrap();
        decode_response_body_for_request(&mut response, None, DEFAULT_MAX_DECODED_BODY_SIZE)
            .unwrap();

        assert!(response.body().is_empty());
        assert_eq!(
            response
                .headers()
                .get(http::header::CONTENT_ENCODING)
                .and_then(|value| value.to_str().ok()),
            Some("gzip")
        );
    }

    #[test]
    fn decode_skips_other_statuses_that_must_not_have_bodies() {
        for status in [
            http::StatusCode::CONTINUE,
            http::StatusCode::NO_CONTENT,
            http::StatusCode::RESET_CONTENT,
        ] {
            let body = b"ignored wire body".to_vec();
            let mut response = http::Response::builder()
                .status(status)
                .header(http::header::CONTENT_ENCODING, "gzip")
                .body(body.clone())
                .unwrap();

            decode_response_body_for_request(&mut response, None, 0).unwrap();

            assert_eq!(response.body(), &body);
            assert_eq!(
                response.headers().get(http::header::CONTENT_ENCODING),
                Some(&http::HeaderValue::from_static("gzip"))
            );
        }
    }

    #[test]
    fn decoded_limit_does_not_bound_an_identity_wire_body() {
        let body = vec![b'x'; 1024];
        let mut response = http::Response::builder().body(body.clone()).unwrap();

        decode_response_body_for_request(&mut response, None, 1).unwrap();

        assert_eq!(response.body(), &body);
    }

    #[test]
    fn every_decoder_rejects_expansion_past_the_configured_limit() {
        const LIMIT: usize = 1024;
        let expanded = vec![b'x'; LIMIT * 64];
        for (encoding, compressed) in [
            ("gzip", gzip(&expanded)),
            ("br", brotli(&expanded)),
            ("zstd", zstd_with_window(&expanded, 10)),
        ] {
            assert!(
                compressed.len() < LIMIT,
                "{encoding} fixture is not compressed"
            );
            let mut response = response_with_encoding(encoding, compressed);
            let error = decode_response_body_for_request(&mut response, None, LIMIT).unwrap_err();

            assert!(
                matches!(error, HttpError::DecodedBodyTooLarge { limit: LIMIT }),
                "unexpected {encoding} error: {error}"
            );
        }
    }

    #[test]
    fn decode_accepts_a_body_exactly_at_the_configured_limit() {
        const LIMIT: usize = 1024;
        let expanded = vec![b'x'; LIMIT];
        for (encoding, body) in [
            ("gzip", gzip(&expanded)),
            ("br", brotli(&expanded)),
            ("zstd", zstd_with_window(&expanded, 23)),
        ] {
            let mut response = response_with_encoding(encoding, body);
            decode_response_body_for_request(&mut response, None, LIMIT).unwrap();
            assert_eq!(response.body(), &expanded, "{encoding} exact limit");
        }
    }

    #[test]
    fn decode_accumulates_a_large_body_across_many_chunks() {
        const BODY_SIZE: usize = 1024 * 1024;
        let expanded: Vec<_> = (0..BODY_SIZE).map(|index| (index % 251) as u8).collect();
        let mut response = response_with_encoding("gzip", gzip(&expanded));

        decode_response_body_for_request(&mut response, None, BODY_SIZE * 2).unwrap();

        assert_eq!(response.body(), &expanded);
    }

    #[test]
    fn decode_rejects_limit_plus_one_without_mutating_response() {
        const LIMIT: usize = 1024;
        let compressed = gzip(&vec![b'x'; LIMIT + 1]);
        let mut response = response_with_encoding("gzip", compressed.clone());

        let error = decode_response_body_for_request(&mut response, None, LIMIT).unwrap_err();

        assert!(matches!(
            error,
            HttpError::DecodedBodyTooLarge { limit: LIMIT }
        ));
        assert_eq!(response.body(), &compressed);
        assert_eq!(
            response.headers().get(http::header::CONTENT_ENCODING),
            Some(&http::HeaderValue::from_static("gzip"))
        );
        assert_eq!(
            response
                .headers()
                .get(http::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some(compressed.len().to_string().as_str())
        );
    }

    #[test]
    fn zero_limit_accepts_empty_and_rejects_nonempty_decoded_bodies() {
        let mut empty = response_with_encoding("gzip", gzip(&[]));
        decode_response_body_for_request(&mut empty, None, 0).unwrap();
        assert!(empty.body().is_empty());

        let mut nonempty = response_with_encoding("gzip", gzip(b"x"));
        assert!(matches!(
            decode_response_body_for_request(&mut nonempty, None, 0),
            Err(HttpError::DecodedBodyTooLarge { limit: 0 })
        ));
    }

    #[test]
    fn stacked_codings_apply_the_limit_to_the_final_representation() {
        let original = b"x";
        let gzip_encoded = gzip(original);
        assert!(gzip_encoded.len() > original.len());
        let wire_body = brotli(&gzip_encoded);
        let mut response = response_with_encoding("gzip, br", wire_body);

        decode_response_body_for_request(&mut response, None, original.len()).unwrap();

        assert_eq!(response.body(), original);
    }

    #[test]
    fn large_stacked_coding_succeeds_at_the_final_body_ceiling() {
        const BODY_SIZE: usize = 1024 * 1024;
        let mut state = 0x9e37_79b9_u32;
        let original: Vec<u8> = (0..BODY_SIZE)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let gzip_encoded = gzip(&original);
        assert!(gzip_encoded.len() > original.len());
        let wire_body = brotli(&gzip_encoded);
        let zstd_encoded = zstd_with_window(&wire_body, 23);
        let mut response = response_with_encoding("gzip, br", wire_body);

        decode_response_body_for_request(&mut response, None, BODY_SIZE).unwrap();

        assert_eq!(response.body(), &original);

        let mut three_layers = response_with_encoding("gzip, br, zstd", zstd_encoded);
        decode_response_body_for_request(&mut three_layers, None, BODY_SIZE).unwrap();
        assert_eq!(three_layers.body(), &original);
    }

    #[test]
    fn exactly_three_content_coding_layers_decode_successfully() {
        let original = b"three-layer-boundary";
        let gzip_encoded = gzip(original);
        let brotli_encoded = brotli(&gzip_encoded);
        let wire_body = zstd_with_window(&brotli_encoded, 23);
        let mut response = response_with_encoding("gzip, br, zstd", wire_body);

        decode_response_body_for_request(&mut response, None, 1024).unwrap();

        assert_eq!(response.body(), original);
    }

    #[test]
    fn identity_only_removes_the_coding_header_and_preserves_the_body() {
        let body = b"already decoded beyond the configured decoded ceiling".to_vec();
        let mut response = response_with_encoding("IDENTITY", body.clone());

        decode_response_body_for_request(&mut response, None, 1).unwrap();

        assert_eq!(response.body(), &body);
        assert!(response
            .headers()
            .get(http::header::CONTENT_ENCODING)
            .is_none());
        assert_eq!(
            response
                .headers()
                .get(http::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some(body.len().to_string().as_str())
        );
    }

    #[test]
    fn empty_content_coding_list_is_treated_as_identity() {
        let body = b"already decoded".to_vec();
        let mut response = response_with_encoding(" , identity, ", body.clone());

        decode_response_body_for_request(&mut response, None, 1024).unwrap();

        assert_eq!(response.body(), &body);
        assert!(response
            .headers()
            .get(http::header::CONTENT_ENCODING)
            .is_none());
        assert_eq!(
            response
                .headers()
                .get(http::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok()),
            Some(body.len().to_string().as_str())
        );
    }

    #[test]
    fn repeated_content_encoding_fields_form_one_ordered_chain() {
        let original = b"repeated-field-chain";
        let gzip_encoded = gzip(original);
        let wire_body = brotli(&gzip_encoded);
        let mut response = response_with_encoding("gzip", wire_body);
        response.headers_mut().append(
            http::header::CONTENT_ENCODING,
            http::HeaderValue::from_static("br"),
        );

        decode_response_body_for_request(&mut response, None, 1024).unwrap();

        assert_eq!(response.body(), original);
        assert!(response
            .headers()
            .get_all(http::header::CONTENT_ENCODING)
            .iter()
            .next()
            .is_none());
    }

    #[test]
    fn content_coding_tokens_are_case_insensitive() {
        let mut response = response_with_encoding("Identity, GZip", gzip(b"case-insensitive"));

        decode_response_body_for_request(&mut response, None, 1024).unwrap();

        assert_eq!(response.body(), b"case-insensitive");
    }

    #[test]
    fn excessive_content_encoding_depth_is_rejected_before_decoding() {
        let body = b"not decoded".to_vec();
        let mut response = response_with_encoding("gzip, br, zstd, gzip", body.clone());

        let error = decode_response_body_for_request(&mut response, None, 1024).unwrap_err();

        assert!(matches!(
            error,
            HttpError::TooManyContentEncodingLayers {
                limit: MAX_CONTENT_ENCODING_LAYERS
            }
        ));
        assert_eq!(response.body(), &body);

        let mut repeated = response_with_encoding("gzip", body.clone());
        for encoding in ["br", "zstd", "gzip"] {
            repeated.headers_mut().append(
                http::header::CONTENT_ENCODING,
                http::HeaderValue::from_static(encoding),
            );
        }
        let error = decode_response_body_for_request(&mut repeated, None, 1024).unwrap_err();
        assert!(matches!(
            error,
            HttpError::TooManyContentEncodingLayers {
                limit: MAX_CONTENT_ENCODING_LAYERS
            }
        ));
        assert_eq!(repeated.body(), &body);
    }

    #[test]
    fn unsupported_content_encoding_is_rejected_without_mutation() {
        let body = vec![b'x'; STACKED_ENCODING_OVERHEAD_ALLOWANCE + 1];
        let mut response = response_with_encoding("deflate", body.clone());

        let error = decode_response_body_for_request(&mut response, None, 0).unwrap_err();

        assert!(matches!(
            error,
            HttpError::ContentDecoding(ContentDecodingError::UnsupportedEncoding(encoding))
                if encoding == "deflate"
        ));
        assert_eq!(response.body(), &body);
        assert_eq!(
            response.headers().get(http::header::CONTENT_ENCODING),
            Some(&http::HeaderValue::from_static("deflate"))
        );
    }

    #[test]
    fn non_ascii_content_encoding_is_rejected_without_mutation() {
        let body = b"opaque".to_vec();
        let mut response = http::Response::builder().body(body.clone()).unwrap();
        response.headers_mut().insert(
            http::header::CONTENT_ENCODING,
            http::HeaderValue::from_bytes(b"\x80").unwrap(),
        );

        let error = decode_response_body_for_request(&mut response, None, 1024).unwrap_err();

        assert!(matches!(
            error,
            HttpError::ContentDecoding(ContentDecodingError::InvalidMetadata(_))
        ));
        assert_eq!(response.body(), &body);
        assert_eq!(
            response
                .headers()
                .get(http::header::CONTENT_ENCODING)
                .unwrap()
                .as_bytes(),
            b"\x80"
        );
    }

    #[test]
    fn zstd_window_policy_is_independent_of_a_small_output_limit() {
        let expanded = b"small response";
        let compressed = zstd_with_window(expanded, 23);
        let mut response = response_with_encoding("zstd", compressed);

        decode_response_body_for_request(&mut response, None, 1024).unwrap();

        assert_eq!(response.body(), expanded);

        let encoded_with_oversized_window = zstd_with_window(expanded, 27);
        let mut oversized = response_with_encoding("zstd", encoded_with_oversized_window.clone());
        let error = decode_response_body_for_request(&mut oversized, None, 1024).unwrap_err();
        assert!(
            matches!(
                &error,
                HttpError::ContentDecodingWindowTooLarge {
                    encoding: ContentCoding::Zstandard,
                    max_window_log: ZSTD_DECODER_MIN_WINDOW_LOG
                }
            ),
            "unexpected oversized-window result: {error:?}"
        );
        assert_eq!(oversized.body(), &encoded_with_oversized_window);
    }

    #[test]
    fn decoder_windows_scale_with_the_output_limit_and_layer_count() {
        assert_eq!(zstd_window_log_max(1024, 0, 0).unwrap(), 26);
        assert_eq!(
            zstd_window_log_max(DEFAULT_MAX_DECODED_BODY_SIZE, 0, 1).unwrap(),
            26
        );
        assert_eq!(
            zstd_window_log_max(DEFAULT_MAX_DECODED_BODY_SIZE, 0, 2).unwrap(),
            25
        );
        assert_eq!(
            zstd_window_log_max(DEFAULT_MAX_DECODED_BODY_SIZE, 0, 3).unwrap(),
            24
        );
        for layers in 1..=MAX_CONTENT_ENCODING_LAYERS {
            assert_eq!(
                zstd_window_log_max(1024, 0, layers).unwrap(),
                ZSTD_DECODER_MIN_WINDOW_LOG
            );
        }
        let non_default_ceiling = DEFAULT_MAX_DECODED_BODY_SIZE / 2;
        assert_eq!(zstd_window_log_max(non_default_ceiling, 0, 1).unwrap(), 25);
        assert_eq!(zstd_window_log_max(non_default_ceiling, 0, 2).unwrap(), 24);
        assert_eq!(zstd_window_log_max(non_default_ceiling, 0, 3).unwrap(), 23);
        assert_eq!(
            zstd_window_log_max(DEFAULT_MAX_DECODED_BODY_SIZE, 2, 1).unwrap(),
            25
        );
        assert!(zstd_window_log_max(1024, 0, MAX_CONTENT_ENCODING_LAYERS + 1).is_err());

        for brotli_layers in 0..=MAX_CONTENT_ENCODING_LAYERS {
            for zstd_layers in 0..=MAX_CONTENT_ENCODING_LAYERS - brotli_layers {
                if zstd_layers == 0 {
                    continue;
                }
                let zstd_log =
                    zstd_window_log_max(DEFAULT_MAX_DECODED_BODY_SIZE, brotli_layers, zstd_layers)
                        .unwrap();
                let aggregate_bytes = brotli_layers * (1usize << BROTLI_DECODER_MAX_WINDOW_LOG)
                    + zstd_layers * (1usize << zstd_log);
                assert!(
                    aggregate_bytes <= 1usize << DECODER_WINDOW_BUDGET_LOG,
                    "brotli={brotli_layers}, zstd={zstd_layers}, aggregate={aggregate_bytes}"
                );
            }
        }

        let original = b"stacked zstd window budget";
        let first = zstd_with_window(original, 23);
        let second = zstd_with_window(&first, 23);
        let wire_body = zstd_with_window(&second, 23);
        let mut accepted = response_with_encoding("zstd, zstd, zstd", wire_body);
        decode_response_body_for_request(&mut accepted, None, 1024).unwrap();
        assert_eq!(accepted.body(), original);

        let oversized_outer = zstd_with_window(&second, 24);
        let mut rejected = response_with_encoding("zstd, zstd, zstd", oversized_outer.clone());
        let error = decode_response_body_for_request(&mut rejected, None, 1024).unwrap_err();
        assert!(
            matches!(
                &error,
                HttpError::ContentDecodingWindowTooLarge {
                    encoding: ContentCoding::Zstandard,
                    max_window_log: ZSTD_DECODER_MIN_WINDOW_LOG
                }
            ),
            "unexpected stacked-window error: {error:?}"
        );
        assert_eq!(rejected.body(), &oversized_outer);
    }

    #[test]
    fn decoded_body_retries_interrupted_main_and_probe_reads() {
        let main = InterruptOnCall {
            inner: Cursor::new(b"abc"),
            calls: 0,
            interrupt_at: 1,
        };
        assert_eq!(read_decoded_body(main, 3, None).unwrap(), b"abc");

        let probe = InterruptOnCall {
            inner: Cursor::new(b"abc"),
            calls: 0,
            interrupt_at: 2,
        };
        assert_eq!(read_decoded_body(probe, 3, None).unwrap(), b"abc");
    }

    #[test]
    fn budgeted_reader_retries_interrupted_main_and_probe_reads() {
        let main_budget = DecodeBudget::new(3);
        let mut main = BudgetedReader::new(
            InterruptOnCall {
                inner: Cursor::new(b"abc"),
                calls: 0,
                interrupt_at: 1,
            },
            main_budget,
        );
        let mut output = [0u8; 3];
        assert_eq!(main.read(&mut output).unwrap(), 3);
        assert_eq!(&output, b"abc");

        let probe_budget = DecodeBudget::new(0);
        let mut probe = BudgetedReader::new(
            InterruptOnCall {
                inner: Cursor::new([]),
                calls: 0,
                interrupt_at: 1,
            },
            probe_budget,
        );
        assert_eq!(probe.read(&mut output[..1]).unwrap(), 0);
    }

    #[test]
    fn shared_budget_counts_output_from_every_decoding_layer() {
        let budget = DecodeBudget::new(5);
        let first_layer = BudgetedReader::new(Cursor::new(b"abc"), budget.clone());
        let second_layer = BudgetedReader::new(first_layer, budget.clone());

        let result = read_decoded_body(second_layer, 3, Some(&budget));
        assert!(
            matches!(
                &result,
                Err(HttpError::ContentDecodingBudgetExceeded { limit: 5 })
            ),
            "unexpected cumulative-budget result: {result:?}"
        );
    }

    #[test]
    fn latched_budget_failure_cannot_become_successful_eof() {
        let budget = DecodeBudget::new(1);
        budget.exceeded.set(true);

        let result = read_decoded_body(Cursor::new([]), 1, Some(&budget));

        assert!(matches!(
            result,
            Err(HttpError::ContentDecodingBudgetExceeded { limit: 1 })
        ));
    }

    #[test]
    fn nested_io_error_source_preserves_the_budget_variant_without_a_latch() {
        let nested = io::Error::other(CodingDecodeError {
            encoding: ContentCoding::Gzip,
            source: io::Error::other(DecodeBudgetExceeded { limit: 7 }),
        });

        assert!(matches!(
            map_decode_error(nested, None),
            HttpError::ContentDecodingBudgetExceeded { limit: 7 }
        ));
    }

    #[test]
    fn raw_encoded_input_is_charged_before_synchronous_decoding() {
        let body = vec![0u8; STACKED_ENCODING_OVERHEAD_ALLOWANCE + 1];
        let mut response = response_with_encoding("gzip", body.clone());

        let error = decode_response_body_for_request(&mut response, None, 0).unwrap_err();

        assert!(matches!(
            error,
            HttpError::ContentDecodingBudgetExceeded {
                limit: STACKED_ENCODING_OVERHEAD_ALLOWANCE
            }
        ));
        assert_eq!(response.body(), &body);
    }

    #[test]
    fn real_stacked_decoders_surface_the_public_cumulative_budget_error() {
        let mut gzip_encoded = Vec::new();
        for _ in 0..5 {
            gzip_encoded.extend_from_slice(&gzip_with_extra(&[], u16::MAX as usize));
        }
        for (encoding, wire_body) in [
            ("gzip, gzip", gzip(&gzip_encoded)),
            ("gzip, br", brotli(&gzip_encoded)),
            ("gzip, zstd", zstd_with_window(&gzip_encoded, 23)),
        ] {
            let mut response = response_with_encoding(encoding, wire_body.clone());

            let error = decode_response_body_for_request(&mut response, None, 0).unwrap_err();

            assert!(
                matches!(
                    &error,
                    HttpError::ContentDecodingBudgetExceeded {
                        limit: STACKED_ENCODING_OVERHEAD_ALLOWANCE
                    }
                ),
                "unexpected {encoding} stacked-budget error: {error:?}"
            );
            assert_eq!(response.body(), &wire_body);
            assert_eq!(
                response
                    .headers()
                    .get(http::header::CONTENT_ENCODING)
                    .and_then(|value| value.to_str().ok()),
                Some(encoding)
            );
        }
    }

    #[test]
    fn corrupt_decoder_errors_retain_the_coding_name() {
        let mut response = response_with_encoding("gzip", b"not gzip".to_vec());

        let error = decode_response_body_for_request(&mut response, None, 1024).unwrap_err();

        assert!(matches!(
            error,
            HttpError::ContentDecoding(ContentDecodingError::Decoder {
                encoding: ContentCoding::Gzip,
                ..
            })
        ));
    }

    /// Encode one fuzz input in the layout documented on
    /// [`fuzz_decode_response_input`].
    fn fuzz_input(
        split_fields: bool,
        ceiling_pages: u16,
        selectors: &[u8],
        body: &[u8],
    ) -> Vec<u8> {
        assert!(
            selectors.len() <= 0b111,
            "selector count must fit three bits"
        );
        let mut input = Vec::with_capacity(3 + selectors.len() + body.len());
        let mut options = selectors.len() as u8;
        if split_fields {
            options |= 0b1000;
        }
        input.push(options);
        input.extend_from_slice(&ceiling_pages.to_be_bytes());
        input.extend_from_slice(selectors);
        input.extend_from_slice(body);
        input
    }

    /// Seed corpus for the `content_decode` fuzz target (VERIFICATION V2).
    ///
    /// Selector bytes: 0 gzip, 1 br, 2 zstd, 3 identity, 4 `GZip`
    /// (case-insensitivity), 5 unsupported token. Ceilings are given in
    /// 16-byte pages, covering exact-limit and over-limit boundaries.
    fn content_decode_seed_corpus() -> Vec<(&'static str, Vec<u8>)> {
        let sixty_four = vec![b'a'; 64];
        let stacked = zstd_with_window(&brotli(&gzip(b"stacked seed body")), 20);
        let mut truncated_gzip = gzip(&sixty_four);
        truncated_gzip.truncate(truncated_gzip.len() / 2);
        vec![
            // Exact-limit success: 64 decoded bytes at a 4-page (64-byte) ceiling.
            (
                "gzip_exact_limit",
                fuzz_input(false, 4, &[0], &gzip(&sixty_four)),
            ),
            // Over-limit rejection: the same body at a 3-page (48-byte) ceiling.
            (
                "gzip_over_limit",
                fuzz_input(false, 3, &[0], &gzip(&sixty_four)),
            ),
            (
                "brotli_small",
                fuzz_input(false, 64, &[1], &brotli(b"brotli seed body")),
            ),
            (
                "zstd_small",
                fuzz_input(false, 64, &[2], &zstd_with_window(b"zstd seed body", 10)),
            ),
            // All three codings stacked in one chain.
            (
                "stacked_gzip_br_zstd",
                fuzz_input(false, 64, &[0, 1, 2], &stacked),
            ),
            // Four non-identity layers must fail the three-layer policy.
            (
                "over_depth_four_layers",
                fuzz_input(
                    false,
                    64,
                    &[0, 0, 0, 0],
                    &gzip(&gzip(&gzip(&gzip(b"deep")))),
                ),
            ),
            // Repeated Content-Encoding field lines forming one ordered chain.
            (
                "repeated_field_lines",
                fuzz_input(true, 64, &[0, 0], &gzip(&gzip(b"repeated fields"))),
            ),
            (
                "case_insensitive_token",
                fuzz_input(false, 64, &[4], &gzip(b"case")),
            ),
            (
                "unsupported_token",
                fuzz_input(false, 64, &[5], b"opaque body"),
            ),
            (
                "identity_only",
                fuzz_input(false, 64, &[3], b"identity body"),
            ),
            // A Zstandard frame declaring a window beyond the derived policy.
            (
                "zstd_window_reject",
                fuzz_input(false, 4, &[2], &zstd_with_window(&sixty_four, 27)),
            ),
            (
                "truncated_gzip",
                fuzz_input(false, 64, &[0], &truncated_gzip),
            ),
            (
                "zero_ceiling_nonempty",
                fuzz_input(false, 0, &[0], &gzip(b"x")),
            ),
        ]
    }

    #[test]
    fn content_decode_seed_corpus_upholds_decode_properties() {
        for (name, input) in content_decode_seed_corpus() {
            // The hook asserts every observable property internally.
            fuzz_decode_response_input(&input);
            // Headerless and truncated inputs must also be handled.
            fuzz_decode_response_input(&input[..input.len().min(2)]);
            let _ = name;
        }
        fuzz_decode_response_input(&[]);
    }

    #[test]
    fn committed_content_decode_corpus_replays_clean() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fuzz")
            .join("corpus")
            .join("content_decode");
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .expect("committed fuzz corpus directory must exist")
            .collect::<Result<_, _>>()
            .expect("fuzz corpus directory must be readable");
        assert!(
            !entries.is_empty(),
            "committed fuzz corpus must not be empty"
        );
        for entry in entries {
            let input = std::fs::read(entry.path()).expect("corpus seed must be readable");
            fuzz_decode_response_input(&input);
        }
    }

    #[test]
    fn content_decode_fuzz_corpus_contains_expected_seeds() {
        let committed =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/content_decode");
        let output_dir =
            std::env::var_os("STARFISH_WRITE_CONTENT_DECODE_CORPUS").map(std::path::PathBuf::from);
        if let Some(dir) = &output_dir {
            std::fs::create_dir_all(dir).unwrap();
        }
        for (name, input) in content_decode_seed_corpus() {
            if let Some(dir) = &output_dir {
                std::fs::write(dir.join(name), &input).unwrap();
            } else {
                assert!(committed.join(name).is_file(), "missing seed {name}");
            }
        }
    }

    #[test]
    fn window_reservations_are_charged_and_released_on_the_thread_ledger() {
        // One zstd layer at the full per-response budget reserves 64 MiB.
        let full = 1usize << DECODER_WINDOW_BUDGET_LOG;
        let mut held = Vec::new();
        for _ in 0..(DECODER_WINDOW_AGGREGATE_BUDGET / full) {
            held.push(
                DecoderWindowReservation::try_reserve(0, 1, DECODER_WINDOW_BUDGET_LOG).unwrap(),
            );
        }

        // The ledger is exactly exhausted: any further window-bearing chain is
        // rejected, while a window-free (gzip-only/identity) chain reserves
        // zero bytes and still succeeds.
        let error =
            DecoderWindowReservation::try_reserve(1, 0, DECODER_WINDOW_BUDGET_LOG).unwrap_err();
        assert!(matches!(
            error,
            HttpError::ContentDecodingWindowBudgetExhausted {
                limit: DECODER_WINDOW_AGGREGATE_BUDGET
            }
        ));
        drop(DecoderWindowReservation::try_reserve(0, 0, DECODER_WINDOW_BUDGET_LOG).unwrap());

        // Releasing one reservation restores exactly its bytes.
        held.pop();
        let reclaimed =
            DecoderWindowReservation::try_reserve(0, 1, DECODER_WINDOW_BUDGET_LOG).unwrap();
        drop(reclaimed);
        drop(held);

        // The ledger returns to its full allowance for later tests on this
        // thread.
        DECODER_WINDOW_LEDGER.with(|ledger| {
            assert_eq!(ledger.get(), DECODER_WINDOW_AGGREGATE_BUDGET);
        });
    }

    #[test]
    fn exhausted_ledger_outside_reactor_preserves_response() {
        let full = 1usize << DECODER_WINDOW_BUDGET_LOG;
        let mut held = Vec::new();
        for _ in 0..(DECODER_WINDOW_AGGREGATE_BUDGET / full) {
            held.push(
                DecoderWindowReservation::try_reserve(0, 1, DECODER_WINDOW_BUDGET_LOG).unwrap(),
            );
        }

        let encoded = zstd_with_window(b"small zstd body", 10);
        let mut rejected = response_with_encoding("zstd", encoded.clone());
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension as _;
        let error = super::decode_response_body_for_request(
            &mut rejected,
            None,
            DEFAULT_MAX_DECODED_BODY_SIZE,
        )
        .unwrap_result()
        .unwrap_err();
        assert!(matches!(
            error,
            HttpError::ContentDecodingWindowBudgetExhausted { .. }
        ));
        assert_eq!(rejected.body(), &encoded);
        assert!(rejected
            .headers()
            .contains_key(http::header::CONTENT_ENCODING));

        // Window-free chains are unaffected by the exhausted ledger.
        let mut gzip_response = response_with_encoding("gzip", gzip(b"still decodes"));
        decode_response_body_for_request(&mut gzip_response, None, DEFAULT_MAX_DECODED_BODY_SIZE)
            .unwrap();
        assert_eq!(gzip_response.body(), b"still decodes");

        drop(held);
        let mut recovered = response_with_encoding("zstd", encoded);
        decode_response_body_for_request(&mut recovered, None, DEFAULT_MAX_DECODED_BODY_SIZE)
            .unwrap();
        assert_eq!(recovered.body(), b"small zstd body");
    }

    #[test]
    fn concurrent_window_bearing_decodes_share_the_aggregate_ledger() {
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension as _;

        // Each single-layer zstd chain at the default ceiling reserves the
        // full 64 MiB per-response window budget, so four fit exactly and a
        // fifth concurrent decode waits for a released reservation. Bodies
        // decode to twice the work slice so every task yields mid-decode and
        // the five reservations genuinely overlap.
        let decoded_len = DECODE_WORK_SLICE_BYTES * 2;
        let encoded = zstd_with_window(&vec![0u8; decoded_len], 20);

        let reactor = starfish_reactor::reactor::Reactor::new();
        let mut tasks = Vec::new();
        for _ in 0..5 {
            let encoded = encoded.clone();
            tasks.push(reactor.spawn_with_result(async move {
                let mut response = response_with_encoding("zstd", encoded);
                super::decode_response_body_for_request(
                    &mut response,
                    None,
                    DEFAULT_MAX_DECODED_BODY_SIZE,
                )
                .await
                .map(|()| response.body().len())
            }));
        }
        reactor.run();

        let results: Vec<_> = tasks.into_iter().map(|task| task.unwrap_result()).collect();
        let successes = results
            .iter()
            .filter(|result| matches!(result, Ok(len) if *len == decoded_len))
            .count();
        let rejections = results
            .iter()
            .filter(|result| {
                matches!(
                    result,
                    Err(HttpError::ContentDecodingWindowBudgetExhausted {
                        limit: DECODER_WINDOW_AGGREGATE_BUDGET
                    })
                )
            })
            .count();
        assert_eq!(
            (successes, rejections),
            (5, 0),
            "unexpected concurrent ledger outcome: {results:?}"
        );

        DECODER_WINDOW_LEDGER.with(|ledger| {
            assert_eq!(ledger.get(), DECODER_WINDOW_AGGREGATE_BUDGET);
        });
    }

    #[test]
    fn unrelated_reactor_work_progresses_during_a_large_decode() {
        let size = DECODE_WORK_SLICE_BYTES * 8;
        assert_sibling_progress("gzip", gzip(&vec![0; size]), size);
        // A stacked representation can cross several work slices while the
        // final layer processes ordinary gzip member metadata and emits no body.
        let members = gzip_with_extra(&[], 32 * 1024).repeat(32);
        assert_sibling_progress("gzip, br", brotli(&members), 0);
    }

    fn assert_sibling_progress(encoding: &'static str, encoded: Vec<u8>, decoded_len: usize) {
        use starfish_core::preemptive_synchronization::future_extension::FutureExtension as _;
        let decode_finished = Rc::new(Cell::new(false));
        let sibling_progress = Rc::new(Cell::new(0usize));

        let reactor = starfish_reactor::reactor::Reactor::new();
        let decode_task = {
            let decode_finished = Rc::clone(&decode_finished);
            let sibling_progress = Rc::clone(&sibling_progress);
            reactor.spawn_with_result(async move {
                let mut response = response_with_encoding(encoding, encoded);
                let result = super::decode_response_body_for_request(
                    &mut response,
                    None,
                    DEFAULT_MAX_DECODED_BODY_SIZE,
                )
                .await;
                decode_finished.set(true);
                // Capture how often the sibling ran strictly before the decode
                // completed.
                (
                    result.map(|()| response.body().len()),
                    sibling_progress.get(),
                )
            })
        };
        let sibling_task = {
            let decode_finished = Rc::clone(&decode_finished);
            let sibling_progress = Rc::clone(&sibling_progress);
            reactor.spawn_with_result(async move {
                while !decode_finished.get() {
                    sibling_progress.set(sibling_progress.get() + 1);
                    cooperative_yield().await;
                }
            })
        };
        reactor.run();

        let (decode_result, progress_during_decode) = decode_task.unwrap_result();
        sibling_task.unwrap_result();
        assert_eq!(decode_result.unwrap(), decoded_len);
        assert!(
            progress_during_decode >= 2,
            "sibling task made no progress during a large decode \
             (progress: {progress_during_decode})"
        );
    }
}
