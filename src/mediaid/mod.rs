//! Content-based media IDs (#47): what per-user data (likes, the orgasm log,
//! later watch history) is keyed by, so it stays with a video through renames,
//! moves and tag edits.
//!
//! A [`MediaId`] is XXH3-128 of the file's media payload, with the metadata
//! left out ([`payload`] says which bytes per format). It is always derivable
//! from the file itself, so the files on disk stay the source of truth: the
//! [`store`] is only a cache of work already done, kept in `CACHE_DIR`.
//!
//! Hashing reads every byte of the library once, so it runs in the
//! background ([`worker`]), shows up in the status panel, resumes after a
//! restart, and only rehashes a file when its stamp (mtime and size)
//! changes. A file someone needs an ID for right now can be hashed straight
//! away with [`worker::IdPass::ensure`].
//!
//! Each catalogue record carries its file's ID with the version it is for
//! ([`FileRecord::content_id`](crate::index::FileRecord::content_id)): seeded
//! from the store at startup, then handed over by the pass as IDs are found.
//! Readers of the catalogue (the recommender) take IDs from there; the store
//! answers by ID (which files have it) and keeps IDs across restarts.
//!
//! Two files with the same payload (an exact copy, or the same streams under
//! different tags) share an ID until #54 decides otherwise.

pub mod payload;
pub mod store;
pub mod worker;

#[cfg(test)]
mod tests;

use std::{fmt, str::FromStr};

/// XXH3-128 of a file's media payload. Shown and parsed as 32 lowercase hex
/// digits; stored as its 16 bytes.
#[derive(
    Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
pub struct MediaId(pub [u8; 16]);

impl MediaId {
    pub fn from_u128(n: u128) -> MediaId {
        MediaId(n.to_be_bytes())
    }
}

impl fmt::Display for MediaId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", u128::from_be_bytes(self.0))
    }
}

impl fmt::Debug for MediaId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MediaId({self})")
    }
}

/// [`MediaId::from_str`] on anything but 32 hex digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadMediaId;

impl fmt::Display for BadMediaId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a media ID is 32 hex digits")
    }
}

impl std::error::Error for BadMediaId {}

impl FromStr for MediaId {
    type Err = BadMediaId;

    fn from_str(s: &str) -> Result<MediaId, BadMediaId> {
        // `from_str_radix` alone would also take a sign and shorter input.
        if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BadMediaId);
        }
        u128::from_str_radix(s, 16)
            .map(MediaId::from_u128)
            .map_err(|_| BadMediaId)
    }
}
