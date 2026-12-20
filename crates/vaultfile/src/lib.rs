//! Pornvault's on-disk format.
//!
//! Every binary file the server keeps is one of two containers, both defined
//! here, byte for byte:
//!
//! * a **snapshot**: one value, written whole and atomically replaced
//!   ([`snapshot`]);
//! * a **log**: a sequence of values, each appended as its own checksummed
//!   frame ([`log`]).
//!
//! [`journal`] pairs the two for a store that changes a few records at a
//! time: a snapshot of every record, and a log of changes since.
//!
//! Values are any [`serde`] type, encoded with [postcard]. The caller picks a
//! [`Store`] (an 8-byte magic and a schema version) for each kind of file, and
//! a file written for one store, or for an older version of it, is refused
//! with a typed [`Error`] instead of being decoded into nonsense.
//!
//! The crate also owns the one way files are replaced: [`write_atomic`] for
//! bytes in memory, [`scratch`] then [`persist`] for a file something else
//! writes, and [`remove_temps`] for what a crash leaves behind.
//!
//! [postcard]: https://postcard.jamesmunns.com/wire-format
//!
//! # Example
//!
//! ```
//! use serde::{Deserialize, Serialize};
//! use vaultfile::{Store, log, snapshot};
//!
//! #[derive(Debug, PartialEq, Serialize, Deserialize)]
//! struct Vote {
//!     id: [u8; 16],
//!     like: bool,
//! }
//!
//! const VOTES: Store = Store::new(*b"PVVOTES\0", 1);
//!
//! # fn main() -> Result<(), vaultfile::Error> {
//! let dir = tempfile::tempdir()?;
//!
//! // A snapshot: the whole value, replaced atomically.
//! let votes = vec![Vote { id: [7; 16], like: true }];
//! snapshot::write(dir.path().join("votes"), &VOTES, &votes, vaultfile::PRIVATE)?;
//! let back: Option<Vec<Vote>> = snapshot::read(dir.path().join("votes"), &VOTES)?;
//! assert_eq!(back.as_ref(), Some(&votes));
//!
//! // A log: one frame per value, appended and fsynced.
//! let path = dir.path().join("votes.log");
//! let mut opened = log::open::<Vote>(&path, &VOTES, vaultfile::PRIVATE)?;
//! assert!(opened.entries.is_empty());
//! opened.appender.push(&Vote { id: [1; 16], like: false })?;
//! drop(opened);
//!
//! let reopened = log::open::<Vote>(&path, &VOTES, vaultfile::PRIVATE)?;
//! assert_eq!(reopened.entries, [Vote { id: [1; 16], like: false }]);
//! assert_eq!(reopened.tail, log::Tail::Clean);
//! # Ok(())
//! # }
//! ```
//!
//! # Format
//!
//! This section is the specification. All fixed-width integers are
//! little-endian. The tests in `tests/format.rs` pin every rule below to
//! literal bytes, so a change to any of them fails the build.
//!
//! ## Header
//!
//! Both containers start with the same 16 bytes:
//!
//! ```text
//!  0                             8         10    11    12               16
//!  ├─────────────────────────────┼─────────┼─────┼─────┼────────────────┤
//!  │ magic                       │ rev     │type │  0  │ version        │
//!  └─────────────────────────────┴─────────┴─────┴─────┴────────────────┘
//!    [u8; 8]                       u16       u8    u8    u32
//! ```
//!
//! | Field | Meaning |
//! |---|---|
//! | `magic` | Which store the file belongs to: [`Store::magic`]. |
//! | `rev` | The revision of this container format, [`REVISION`]. It changes only when something in this section changes. |
//! | `type` | `1` for a snapshot, `2` for a log ([`Kind`]). |
//! | reserved | Always `0`. |
//! | `version` | The store's schema version: [`Store::version`]. |
//!
//! A reader checks every header byte, in that order, and refuses the file at
//! the first mismatch ([`Error::Magic`], [`Error::Revision`], [`Error::Kind`],
//! [`Error::Reserved`], [`Error::Version`]). A file shorter than its fixed
//! parts is [`Error::TooShort`].
//!
//! ## Snapshot
//!
//! ```text
//!  ┌──────────┬───────────────────────────────┬──────────┐
//!  │ header   │ body                          │ check    │
//!  └──────────┴───────────────────────────────┴──────────┘
//!    16 B       postcard(value)                 u64
//!
//!  check = XXH3-64(header ‖ body)
//! ```
//!
//! The body is exactly one postcard value and runs up to the check. A check
//! that doesn't match is [`Error::Check`]; a body that holds more than one
//! value is [`Error::TrailingBytes`].
//!
//! ## Log
//!
//! ```text
//!  ┌──────────┬───────────┬───────────┬─────┬───────────┐
//!  │ header   │ frame 0   │ frame 1   │ ... │ frame n   │
//!  └──────────┴───────────┴───────────┴─────┴───────────┘
//!
//!  frame:
//!  ┌──────────┬───────────────────────────┬──────────┐
//!  │ len      │ body                      │ check    │
//!  └──────────┴───────────────────────────┴──────────┘
//!    u32        len bytes: postcard(value)  u32
//!
//!  check = low 32 bits of XXH3-64(len ‖ body)
//! ```
//!
//! `len` is the body's length in bytes, at most [`MAX_FRAME`] (16 MiB). A
//! larger value can only come from damage, so it ends the log without the
//! reader trying to allocate it.
//!
//! Frames are read in order. The first frame that runs past the end of the
//! file, has a bad length, fails its check or does not decode ends the log:
//! every frame before it is kept, and [`log::Tail`] says why reading stopped.
//! A crash in the middle of an append therefore loses that append only.
//! [`log::open`] cuts the file back to its last good frame before it appends
//! anything, so a torn frame never hides later ones.
//!
//! ## Values
//!
//! Bodies use the postcard 1 wire format. It is not self-describing: field
//! names and types are not stored, only values in declaration order. So a
//! type written to a store must not use serde features that need a
//! self-describing format (`#[serde(skip_serializing_if)]`, `untagged`,
//! `flatten`, `deserialize_any`), and any change to the type, including
//! reordering its fields, needs a new [`Store::version`].
//!
//! ## Writing
//!
//! [`write_atomic`] writes a temporary file named `.tmp-*` in the target's
//! directory, with the final mode, `fsync`s it, renames it over the target
//! and `fsync`s the directory: a crash leaves the old file or the new one,
//! never a mix. [`log::Appender`] writes each batch of frames with one
//! `write` and one `fdatasync`; if either fails it cuts the file back to
//! where the batch began.

#![forbid(unsafe_code)]
#![deny(
    missing_docs,
    missing_debug_implementations,
    clippy::missing_errors_doc
)]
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

mod atomic;
mod check;
mod header;
pub mod journal;
pub mod log;
pub mod snapshot;

pub use atomic::{TEMP_PREFIX, persist, remove_temps, scratch, write_atomic};
pub use header::{HEADER_LEN, Kind};
pub use tempfile::TempPath;

/// The container format revision written to, and required in, every header.
pub const REVISION: u16 = 1;

/// The largest body a log frame may hold: 16 MiB.
pub const MAX_FRAME: u32 = 1 << 24;

/// File mode for files only the server's user may read: `0600`.
pub const PRIVATE: u32 = 0o600;

/// File mode for files anyone on the machine may read: `0644`.
pub const READABLE: u32 = 0o644;

/// A kind of file: its magic and the version of the type stored in it.
///
/// Give every store its own magic, and bump its version whenever the stored
/// type changes in any way. Files from another store or version are then
/// refused, not misread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Store {
    /// Eight bytes that name the store, conventionally ASCII padded with
    /// NULs (`*b"PVIDS\0\0\0"`).
    pub magic: [u8; 8],
    /// The schema version of the stored type.
    pub version: u32,
}

impl Store {
    /// A store with this magic and version.
    pub const fn new(magic: [u8; 8], version: u32) -> Store {
        Store { magic, version }
    }
}

/// Why a file could not be read or written.
#[derive(Debug)]
pub enum Error {
    /// Reading or writing the file failed.
    Io(io::Error),
    /// The file is shorter than the fixed parts of its container.
    TooShort {
        /// The file's length in bytes.
        len: u64,
    },
    /// The file belongs to another store, or isn't one of ours.
    Magic {
        /// The magic found in the file.
        found: [u8; 8],
    },
    /// The file uses another revision of the container format.
    Revision {
        /// The revision found in the file.
        found: u16,
    },
    /// The file is the other kind of container, or not one at all.
    Kind {
        /// The type byte found in the file.
        found: u8,
        /// The kind that was expected.
        want: Kind,
    },
    /// The reserved header byte is not zero.
    Reserved {
        /// The byte found in the file.
        found: u8,
    },
    /// The file holds another version of the store's type.
    Version {
        /// The version found in the file.
        found: u32,
        /// The version that was expected.
        want: u32,
    },
    /// A snapshot's checksum doesn't match its contents.
    Check,
    /// A snapshot's body holds more bytes than its value.
    TrailingBytes {
        /// How many bytes were left over.
        count: usize,
    },
    /// A value could not be encoded.
    Encode(postcard::Error),
    /// A snapshot's body passed its check but is not a value of the type.
    Decode(postcard::Error),
    /// A log frame's body would be larger than [`MAX_FRAME`].
    TooLarge {
        /// The body's length in bytes.
        len: usize,
    },
    /// An earlier append failed and the file could not be cut back to its
    /// last good frame, so this appender refuses to write more. Reopen the
    /// log with [`log::open`].
    Poisoned,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::TooShort { len } => write!(f, "file is too short ({len} bytes)"),
            Error::Magic { found } => {
                write!(
                    f,
                    "not a file of this store (magic {})",
                    found.escape_ascii()
                )
            }
            Error::Revision { found } => {
                write!(f, "container revision {found}, expected {REVISION}")
            }
            Error::Kind { found, want } => write!(f, "container type {found}, expected {want}"),
            Error::Reserved { found } => write!(f, "reserved header byte is {found}, not 0"),
            Error::Version { found, want } => write!(f, "store version {found}, expected {want}"),
            Error::Check => f.write_str("checksum mismatch"),
            Error::TrailingBytes { count } => write!(f, "{count} bytes after the value"),
            Error::Encode(e) => write!(f, "cannot encode: {e}"),
            Error::Decode(e) => write!(f, "cannot decode: {e}"),
            Error::TooLarge { len } => {
                write!(
                    f,
                    "frame body of {len} bytes is over the {MAX_FRAME}-byte limit"
                )
            }
            Error::Poisoned => f.write_str("an earlier append could not be undone; reopen the log"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Encode(e) | Error::Decode(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

/// An I/O error stays itself; any other becomes [`io::ErrorKind::Other`].
impl From<Error> for io::Error {
    fn from(e: Error) -> io::Error {
        match e {
            Error::Io(e) => e,
            other => io::Error::other(other),
        }
    }
}

/// A file length as a `u64`.
fn len64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}
