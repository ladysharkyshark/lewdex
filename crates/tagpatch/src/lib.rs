//! Edit the tags and attachments of MP4 and Matroska files without re-muxing.
//!
//! `tagpatch` changes metadata the way a careful hex editor would: it reads the
//! few header structures it needs, works out the new bytes, and describes the
//! result as a [`Plan`], a list of literal bytes and ranges to copy from the
//! source. Media data is never parsed, decoded or loaded into memory, and every
//! box or element that the edit does not touch is kept byte for byte.
//!
//! | Format | Module | What can be edited |
//! |---|---|---|
//! | MP4, M4V, M4A, MOV (ISO BMFF) | [`mp4`] | iTunes-style items in `moov/udta/meta/ilst` |
//! | Matroska, WebM | [`mkv`] | global `Tags`, `Attachments`, the Segment `Title` |
//!
//! The crate does not open paths or write files, and it attaches no meaning to
//! tag names: it edits keys and values. Mapping fields such as "title" or
//! "cover art" to keys is left to the caller.
//!
//! # Example
//!
//! Set the title of an MP4 file and write the result to a new file:
//!
//! ```no_run
//! use std::fs::{File, OpenOptions};
//!
//! use tagpatch::mp4;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut src = File::open("in.mp4")?;
//!
//! let mut edit = mp4::Edit::new();
//! edit.set_text("©nam", ["Holiday 2026"]).remove("©cmt");
//! let plan = mp4::plan(&mut src, &edit, &mp4::Options::default())?;
//!
//! let mut out = OpenOptions::new().write(true).create_new(true).open("out.mp4")?;
//! plan.write_to(&mut src, &mut out)?;
//! out.sync_all()?;
//! # Ok(())
//! # }
//! ```
//!
//! The same with Matroska, which also handles attachments:
//!
//! ```no_run
//! use std::fs::{File, OpenOptions};
//!
//! use tagpatch::mkv;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut src = File::open("in.mkv")?;
//!
//! let mut edit = mkv::Edit::new();
//! edit.tags.set("TITLE", ["Holiday 2026"]).clear("COMMENT");
//! edit.remove_attachments(|f| f.mime.starts_with("image/"))
//!     .add_attachment(mkv::NewAttachment {
//!         name: "cover.jpg".into(),
//!         media_type: "image/jpeg".into(),
//!         description: None,
//!         data: std::fs::read("cover.jpg")?,
//!     });
//! let plan = mkv::plan(&mut src, &edit, &mkv::Options::default())?;
//!
//! let mut out = OpenOptions::new().write(true).create_new(true).open("out.mkv")?;
//! plan.write_to(&mut src, &mut out)?;
//! out.sync_all()?;
//! # Ok(())
//! # }
//! ```
//!
//! # Executing a plan
//!
//! A [`Plan`] is the complete output, so it can be carried out in two ways.
//!
//! * **Streaming**, always possible: [`Plan::write_to`] writes the whole output
//!   to any [`Write`](std::io::Write), copying source ranges in chunks (and
//!   through [`std::io::copy`], which lets the kernel copy between two files
//!   directly where it can).
//! * **Patching**, when [`Plan::is_in_place`] holds: every source range keeps
//!   its offset, so the output is the source with the ranges in
//!   [`Plan::patches`] overwritten, truncated or extended to [`Plan::len`]. A
//!   metadata edit on a file that already has padding usually touches a few
//!   kilobytes this way, however large the file is.
//!
#![doc = include_str!("../doc/plan.svg")]
//!
//! ```no_run
//! use std::fs::File;
//! use std::io::{self, Seek, SeekFrom, Write};
//!
//! use tagpatch::Plan;
//!
//! /// Applies `plan` to the file it was made from, which must be open for
//! /// writing and must not have changed since.
//! fn patch(plan: &Plan, file: &mut File) -> io::Result<()> {
//!     if !plan.is_in_place() {
//!         return Err(io::Error::other("the plan moves data; stream it instead"));
//!     }
//!     if file.metadata()?.len() != plan.source_len() {
//!         return Err(io::Error::other("the file changed since planning"));
//!     }
//!     for (offset, bytes) in plan.patches() {
//!         file.seek(SeekFrom::Start(offset))?;
//!         file.write_all(bytes)?;
//!     }
//!     file.set_len(plan.len())?;
//!     file.sync_all()
//! }
//! ```
//!
//! Patching a file in place is not atomic: a crash part way through leaves a
//! mix of old and new bytes. Where that matters, patch a copy of the file (on a
//! copy-on-write filesystem a reflinked clone costs almost nothing and shares
//! every untouched block with the original) and rename it over the original,
//! or stream to a new file and rename that.
//!
//! A plan refers to its source by offset, so the source must not change
//! between planning and execution. [`Plan::write_to`] refuses a source whose
//! length differs from [`Plan::source_len`], but it cannot detect a change that
//! keeps the length. Plan and execute while you have the file to yourself.
//!
//! # Padding
//!
//! Both writers leave padding (an MP4 `free` box, a Matroska `Void` element)
//! behind the metadata they rebuild, except where nothing follows it (an MP4
//! file whose `moov` is the last box grows and shrinks at the end of the file
//! instead). The first edit of a file that has no room
//! moves the data behind the metadata once; later edits that fit in the
//! padding move nothing and produce an in-place plan. The amount is set by
//! [`mp4::Options::padding`] and [`mkv::Options::padding`].
//!
//! # Guarantees
//!
//! * **No re-muxing.** Media data (`mdat`, Clusters) is copied, never decoded.
//!   Positions that point into moved data (MP4 chunk offsets, Matroska
//!   SeekHead and Cues positions) are updated; nothing else is rewritten.
//! * **No panics on any input.** Every index, size computation and conversion
//!   on a value read from a file is checked; a value out of range is an
//!   [`Error`]. The library is built with Clippy's `indexing_slicing`,
//!   `arithmetic_side_effects`, `unwrap_used`, `expect_used` and `panic` lints
//!   denied, and is exercised with truncated, mutated and hostile files.
//! * **Bounded memory.** Only metadata structures are read into memory, up to
//!   [`mp4::Options::mem_limit`] and [`mkv::Options::mem_limit`] bytes.
//!   Allocations sized by a file are made fallibly, so an impossible size is an
//!   error rather than an abort. Lists of boxes or elements are capped at
//!   [`MAX_CHILDREN`] entries.
//! * **No `unsafe` code.**
//! * **Refuse rather than guess.** A file that is damaged, or uses a layout the
//!   writers cannot edit safely, is refused with [`Error::Malformed`] or
//!   [`Error::Unsupported`] instead of being rewritten on a best-effort basis.
//!   The module docs list what each writer refuses.
//!
//! # Minimum supported Rust version
//!
//! Rust 1.88 (the crate uses `let` chains). Raising it is not considered a
//! breaking change.

#![forbid(unsafe_code)]
#![deny(
    missing_docs,
    missing_debug_implementations,
    clippy::missing_errors_doc
)]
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

// Compile and run the README's examples with the other doc tests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

pub mod mkv;
pub mod mp4;
mod plan;

pub use plan::{Piece, Plan};

/// Everything that can go wrong while reading, planning, or writing.
///
/// The `String` in each variant is a human-readable explanation, meant for logs
/// and error messages; its wording is not part of the API.
#[derive(Debug)]
pub enum Error {
    /// Reading the source failed.
    Io(io::Error),
    /// The source length no longer matches the plan.
    SourceChanged {
        /// The length observed while writing.
        actual: u64,
        /// The length used to create the plan.
        planned: u64,
    },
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
            Error::SourceChanged { actual, planned } => write!(
                f,
                "source changed since planning ({actual} bytes, planned for {planned})"
            ),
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

/// `std::result::Result` with this crate's [`Error`].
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
