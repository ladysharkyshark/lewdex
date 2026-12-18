//! MP4 / M4V / MOV-family files: the iTunes-style item list in
//! `moov/udta/meta/ilst`.
//!
//! Keys are the item's four-character code (`©nam`, `desc`, ...; each `char` one
//! Latin-1 byte) or `----:<mean>:<name>` for freeform items. [`plan`] replaces or
//! removes whole items; every other item and every other box is kept byte for
//! byte, and media data is never read into memory.
//!
//! ```text
//! ftyp
//! moov                    read into memory, written back whole
//! +-- mvhd, trak, ...     copied; chunk offsets updated if mdat moves
//! +-- udta                (created when missing)
//!     +-- meta            full box: version and flags, then children
//!         +-- hdlr        "mdir"
//!         +-- ilst        rebuilt: edited items replaced, others copied
//!         |   +-- (c)nam  an item: its key is the box type
//!         |   |   +-- data    type (1 = UTF-8 text) and value
//!         |   +-- ----    a freeform item
//!         |       +-- mean    "com.apple.iTunes"
//!         |       +-- name    "MOOD"
//!         |       +-- data
//!         +-- free        padding, absorbing later size changes
//! mdat                    never read; moved only when moov must grow
//! ```
//!
//! Padding: the `ilst` is followed by a `free` box. An edit that fits in the old
//! `ilst` plus that padding moves nothing ([`Plan::is_in_place`]). One that does
//! not fit grows `moov` by [`Options::padding`], which moves whatever follows
//! `moov`; chunk offsets (`stco` / `co64`) are adjusted, and `stco` tables are
//! rewritten as `co64` when the data they point at moves past 4 GiB. When `moov`
//! is the last box, it simply grows or shrinks at the end of the file.
//!
//! Refused rather than risked: a `moov` with a 64-bit size or larger than
//! [`Options::mem_limit`], a QuickTime-style `meta` without version/flags,
//! growing `moov` when something other than `mdat` / `free` / `skip` / `wide`
//! follows it (fragments, `sidx`).
//!
//! Reading tags is out of scope: [`read`] only locates and walks boxes. Parse
//! the item list with a tag library, or with [`read::children`].
//!
//! # Example
//!
//! ```
//! use std::io::Cursor;
//!
//! use tagpatch::mp4::{self, Data, Edit, Options, read};
//!
//! # fn bx(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
//! #     let mut v = u32::try_from(body.len() + 8).unwrap().to_be_bytes().to_vec();
//! #     v.extend_from_slice(typ);
//! #     v.extend_from_slice(body);
//! #     v
//! # }
//! # fn main() -> tagpatch::Result<()> {
//! // A tiny file: ftyp, then media data, then an empty moov.
//! let mut file = bx(b"ftyp", b"isom\0\0\0\0isom");
//! file.extend(bx(b"mdat", &[0xAB; 100]));
//! file.extend(bx(b"moov", &[]));
//! let mut src = Cursor::new(file);
//!
//! let mut edit = Edit::new();
//! edit.set_text("©nam", ["A title"])
//!     .set_text("----:com.apple.iTunes:MOOD", ["calm", "warm"])
//!     .set("covr", vec![Data::Binary(vec![0xFF, 0xD8, 0xFF])]);
//! let plan = mp4::plan(&mut src, &edit, &Options::default())?;
//! // `moov` is the last box, so it grows at the end and nothing moves.
//! assert!(plan.is_in_place());
//!
//! let mut out = Vec::new();
//! plan.write_to(&mut src, &mut out)?;
//!
//! // moov/udta/meta/ilst now holds the three items.
//! let moov = read::header_boxes(&mut Cursor::new(&out), 1 << 10, 1 << 20)?.moov;
//! let udta = read::child(&moov[8..], b"udta").unwrap();
//! let meta = read::child(udta, b"meta").unwrap();
//! let ilst = read::child(&meta[4..], b"ilst").unwrap(); // skip version and flags
//! let keys: Vec<[u8; 4]> = read::children(ilst).map(|(key, _)| key).collect();
//! assert_eq!(keys, [*b"\xA9nam", *b"----", *b"covr"]);
//! # Ok(())
//! # }
//! ```

pub mod read;
mod write;

use std::io::{Read, Seek};

use crate::{Plan, Result};

/// One `data` atom of an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Data {
    /// UTF-8 text (well-known type 1).
    Text(String),
    /// Bytes with the implicit / reserved type 0.
    Binary(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    Set(String, Vec<Data>),
    Remove(String),
}

/// Changes to the item list, applied in order.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Edit {
    ops: Vec<Op>,
}

impl Edit {
    /// An edit that changes nothing.
    pub fn new() -> Edit {
        Edit::default()
    }

    /// Replaces every item named `key` with one item holding `data` (one `data`
    /// atom each), at the place of the first old one (or at the end). No data
    /// means [`remove`](Self::remove).
    ///
    /// `key` is a four-character code, each `char` standing for one Latin-1
    /// byte (`"©nam"` is the bytes `A9 6E 61 6D`), or `----:<mean>:<name>` for
    /// a freeform item. Any other key makes [`plan`] fail with
    /// [`Error::InvalidEdit`](crate::Error::InvalidEdit).
    pub fn set(&mut self, key: &str, data: Vec<Data>) -> &mut Self {
        if data.is_empty() {
            return self.remove(key);
        }
        self.ops.push(Op::Set(key.to_owned(), data));
        self
    }

    /// [`set`](Self::set) with one text `data` atom per value.
    pub fn set_text<I, S>(&mut self, key: &str, values: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let data = values.into_iter().map(|v| Data::Text(v.into())).collect();
        self.set(key, data)
    }

    /// [`set`](Self::set) with one binary `data` atom.
    pub fn set_binary(&mut self, key: &str, bytes: Vec<u8>) -> &mut Self {
        self.set(key, vec![Data::Binary(bytes)])
    }

    /// Removes every item named `key`.
    pub fn remove(&mut self, key: &str) -> &mut Self {
        self.ops.push(Op::Remove(key.to_owned()));
        self
    }

    /// Whether the edit has no operations. Planning an empty edit is not
    /// necessarily a no-op: a file without an `ilst` gets an empty one, and
    /// the padding behind it is adjusted as for any other edit.
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
}

/// Tunables for [`plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// `free` padding added when an edit does not fit (at least 8 bytes, at
    /// most [`MAX_PADDING`](crate::MAX_PADDING)).
    pub padding: u64,
    /// Padding larger than this is given back when that moves nothing (`moov`
    /// is the last box).
    pub max_padding: u64,
    /// Largest `moov` read into memory.
    pub mem_limit: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            padding: 32 * 1024,
            max_padding: 256 * 1024,
            mem_limit: 512 << 20,
        }
    }
}

/// Plans the result of applying `edit` to the MP4 file `src`.
///
/// Reads the top-level box headers and `moov`; media data is not read.
///
/// # Errors
///
/// * [`Error::Io`](crate::Error::Io) if reading `src` fails.
/// * [`Error::Malformed`](crate::Error::Malformed) if `src` is not a
///   well-formed MP4 file (no `moov`, a box that overruns its parent, ...).
/// * [`Error::Unsupported`](crate::Error::Unsupported) for the layouts listed
///   in the [module documentation](self), and for a `moov` larger than
///   [`Options::mem_limit`].
/// * [`Error::InvalidEdit`](crate::Error::InvalidEdit) for a key that is not a
///   valid item name, or [`Options::padding`] out of range.
pub fn plan<R: Read + Seek + ?Sized>(src: &mut R, edit: &Edit, opts: &Options) -> Result<Plan> {
    write::plan(src, edit, opts)
}

/// A top-level box: offset, header length, total size and type.
///
/// ```text
/// +-----------+-----------+-----------------+--------------------+
/// | size      | type      | largesize       | payload            |
/// | 4 B       | 4 B       | 8 B, if size==1 |                    |
/// +-----------+-----------+-----------------+--------------------+
/// ^ start                                   ^ start + header_len ^ end()
/// |<------------------------- size ----------------------------->|
/// ```
///
/// A `size` field of 0 means the box runs to the end of the file; `size` here
/// is then the actual length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxInfo {
    /// Offset of the first header byte.
    pub start: u64,
    /// Header length: 8, or 16 with a 64-bit size.
    pub header_len: u64,
    /// Total size, header included.
    pub size: u64,
    /// The box type (four-character code).
    pub typ: [u8; 4],
}

impl BoxInfo {
    /// Offset just past the box (saturating at `u64::MAX`).
    pub fn end(&self) -> u64 {
        self.start.saturating_add(self.size)
    }
}

/// The top-level boxes of `src`, reading headers only. A truncated trailing
/// `mdat` (an interrupted download) is clamped to the end of the file; any other
/// box running past the end is an error.
///
/// # Errors
///
/// [`Error::Io`](crate::Error::Io) if reading fails,
/// [`Error::Malformed`](crate::Error::Malformed) for a corrupt box size or a
/// box running past the end of the file, and
/// [`Error::Unsupported`](crate::Error::Unsupported) for more than
/// [`MAX_CHILDREN`](crate::MAX_CHILDREN) boxes.
pub fn top_level_boxes<R: Read + Seek + ?Sized>(src: &mut R) -> Result<Vec<BoxInfo>> {
    let len = src.seek(std::io::SeekFrom::End(0))?;
    write::top_level(src, len)
}
