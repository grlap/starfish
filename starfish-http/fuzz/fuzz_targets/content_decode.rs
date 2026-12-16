#![no_main]
//! Fuzzes the bounded content-decoding pipeline (VERIFICATION V2).
//!
//! The crate-side hook decodes an attacker-shaped `Content-Encoding` chain and
//! wire body under a fuzzer-selected final-size ceiling and asserts the HT-3
//! bounds: final size, layer depth, no mutation on error, and balanced
//! aggregate decoder-window accounting. Seed corpus:
//! `fuzz/corpus/content_decode/` (verified by the
//! `content_decode_fuzz_corpus_contains_expected_seeds` test in `content_coding.rs`).

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    starfish_http::fuzz_decode_response_input(data);
});
