//! Tag and attachment editing for MP4 and Matroska files, at the byte level.
//!
//! The crate never opens paths, never writes files and knows nothing about what
//! the tags mean. It reads a source through `Read + Seek`, applies a key-level
//! edit, and returns a [`Plan`]: the complete output as a list of literal bytes
//! and ranges of the source. The caller decides how to execute it:
//!
//! * when [`Plan::is_in_place`] holds, every byte copied from the source stays at
//!   its offset, so the output is the source with a few ranges overwritten
//!   ([`Plan::patches`]) and maybe a new length. On a copy-on-write filesystem a
//!   cloned file patched this way shares almost every block with the original;
//! * otherwise the output is streamed with [`Plan::write_to`] (media data is
//!   copied in chunks, never held in memory).
//!
//! Neither writer re-muxes or re-encodes anything. Every box / element that an
//! edit does not touch is kept byte for byte, and both formats leave padding
//! (`free` boxes, `Void` elements) behind the rebuilt metadata so later edits fit
//! in place.
//!
//! * [`mp4`]: the iTunes-style `moov/udta/meta/ilst` item list.
//! * [`mkv`]: global `Tags`, `Attachments` and the Segment title.

// Nothing a file contains may make the library panic: every index, every
// arithmetic operation on a size or offset and every conversion is checked, and
// a value out of range is an `Error`. Tests may panic freely.
#![cfg_attr(
    not(test),
    deny(
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
    )
)]

use std::{fmt, io};

pub mod mkv;
pub mod mp4;
mod plan;

pub use plan::{Piece, Plan};

/// Everything that can go wrong while reading or planning.
#[derive(Debug)]
pub enum Error {
    /// Reading the source failed.
    Io(io::Error),
    /// The source is not a well-formed file of the expected format.
    Malformed(String),
    /// The source is well-formed but uses a layout this crate does not edit.
    Unsupported(String),
    /// The edit itself cannot be applied (for example a key that cannot be encoded).
    InvalidEdit(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "i/o error: {e}"),
            Error::Malformed(s) => write!(f, "malformed file: {s}"),
            Error::Unsupported(s) => write!(f, "unsupported: {s}"),
            Error::InvalidEdit(s) => write!(f, "invalid edit: {s}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Most padding either writer adds in one go ([`mp4::Options::padding`],
/// [`mkv::Options::padding`]).
pub const MAX_PADDING: u64 = 1 << 30;

/// Most children one box / element list may have. Real files have a few
/// thousand at most (Clusters of a long video, items of a tag list); a file
/// made of millions of tiny boxes is refused instead of being turned into
/// tens of times its size in bookkeeping.
pub const MAX_CHILDREN: usize = 1 << 22;

pub(crate) fn malformed(m: impl Into<String>) -> Error {
    Error::Malformed(m.into())
}

pub(crate) fn unsupported(m: impl Into<String>) -> Error {
    Error::Unsupported(m.into())
}

/// An internal invariant does not hold: a bug in this crate, reported as an
/// error instead of a panic or a corrupt output.
pub(crate) fn internal(m: &str) -> Error {
    Error::Unsupported(format!("internal error: {m}"))
}

/// A zero-filled buffer of `n` bytes for data read from a file. Allocated
/// fallibly: a size the allocator cannot satisfy is an error, not a
/// capacity-overflow panic or an abort.
pub(crate) fn zeroed(n: usize) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n)
        .map_err(|_| unsupported(format!("cannot allocate {n} bytes")))?;
    v.resize(n, 0);
    Ok(v)
}

/// `a + b` for sizes and offsets read from a file.
pub(crate) fn add(a: u64, b: u64) -> Result<u64> {
    a.checked_add(b)
        .ok_or_else(|| malformed("size or offset out of range"))
}

/// `buf[start..end]` for offsets that came from a file.
pub(crate) fn range<T>(buf: &[T], start: u64, end: u64) -> Result<&[T]> {
    let s = usize::try_from(start).ok();
    let e = usize::try_from(end).ok();
    s.zip(e)
        .and_then(|(s, e)| buf.get(s..e))
        .ok_or_else(|| malformed("offset outside its parent"))
}
