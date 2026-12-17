//! Names of on-disk cache entries.
//!
//! A key is XXH3-128 over an explicit byte encoding of its inputs, so it is
//! the same on every build: unlike `DefaultHasher`, whose algorithm may change
//! between Rust releases, and unlike `Hash` impls, whose byte streams aren't
//! specified. 128 bits make an accidental collision (which would serve one
//! file's thumbnail for another) negligible at any library size. The inputs
//! are the owner's own file names, not attacker-chosen, so a keyed or
//! cryptographic hash would buy nothing here.
//!
//! Every field is length-prefixed, so `("ab", "c")` and `("a", "bc")` differ.

use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

pub struct Key(Vec<u8>);

impl Key {
    /// Starts a key in its own namespace (`"thumb"`, `"meta"`, ...).
    pub fn new(domain: &str) -> Key {
        Key(Vec::with_capacity(128)).bytes(domain.as_bytes())
    }

    pub fn bytes(mut self, b: &[u8]) -> Key {
        self.0.extend_from_slice(&(b.len() as u64).to_le_bytes());
        self.0.extend_from_slice(b);
        self
    }

    pub fn str(self, s: &str) -> Key {
        self.bytes(s.as_bytes())
    }

    pub fn os_str(self, s: &OsStr) -> Key {
        self.bytes(s.as_bytes())
    }

    pub fn u64(self, n: u64) -> Key {
        self.bytes(&n.to_le_bytes())
    }

    pub fn i64(self, n: i64) -> Key {
        self.bytes(&n.to_le_bytes())
    }

    /// 32 lowercase hex digits.
    pub fn finish(&self) -> String {
        format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_and_unambiguous() {
        // Pinned (checked against python-xxhash's xxh3_128 over the same
        // bytes): a change here would silently invalidate every cache.
        assert_eq!(
            Key::new("thumb").str("a").u64(1).finish(),
            "0d6942d1381ba94fe0a5280455a8d54e"
        );
        assert_eq!(Key::new("t").finish().len(), 32);
        assert_ne!(
            Key::new("t").str("ab").str("c").finish(),
            Key::new("t").str("a").str("bc").finish()
        );
        assert_ne!(
            Key::new("a").str("x").finish(),
            Key::new("b").str("x").finish()
        );
    }
}
