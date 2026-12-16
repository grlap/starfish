#[inline]
pub fn worker_seed(logical_iter: u64, tid: usize) -> u64 {
    // SplitMix64-style mixing so adjacent logical iterations and thread IDs are independent.
    let mut x = 0x57A8_F15B_9E37_79B9u64
        ^ logical_iter.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (tid as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}
