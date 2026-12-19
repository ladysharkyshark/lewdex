//! The two checksums, both XXH3-64.

use xxhash_rust::xxh3::xxh3_64;

/// A snapshot's check: XXH3-64 of the header and body.
pub(crate) fn snapshot(covered: &[u8]) -> u64 {
    xxh3_64(covered)
}

/// A frame's check: the low 32 bits of XXH3-64 of its length and body.
pub(crate) fn frame(covered: &[u8]) -> u32 {
    // Truncation is the point: the low half.
    (xxh3_64(covered) & 0xFFFF_FFFF) as u32
}
