//! MP4 / M4V / MOV-family files: the iTunes-style item list in
//! `moov/udta/meta/ilst`.
//!
//! Keys are the item's four-character code (`©nam`, `desc`, ...; each `char` one
//! Latin-1 byte) or `----:<mean>:<name>` for freeform items. [`plan`] replaces or
//! removes whole items; every other item and every other box is kept byte for
//! byte, and media data is never read into memory.
//!
//! Padding: the `ilst` is followed by a `free` box. An edit that fits in the old
//! `ilst` plus that padding moves nothing ([`Plan::is_in_place`]). One that does
//! not fit grows `moov` by [`Options::padding`], which moves whatever follows
//! `moov`; chunk offsets (`stco` / `co64`) are adjusted. When `moov` is the last
//! box, it simply grows or shrinks at the end of the file.
//!
//! Refused rather than risked: a `moov` with a 64-bit size or larger than
//! [`Options::mem_limit`], a QuickTime-style `meta` without version/flags,
//! growing `moov` when something other than `mdat` / `free` / `skip` / `wide`
//! follows it (fragments, `sidx`), and chunk offsets that would overflow `stco`.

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
    pub fn new() -> Edit {
        Edit::default()
    }

    /// Replaces every item named `key` with one item holding `data` (one `data`
    /// atom each), at the place of the first old one (or at the end). No data
    /// means [`remove`](Self::remove).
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
pub fn plan<R: Read + Seek + ?Sized>(src: &mut R, edit: &Edit, opts: &Options) -> Result<Plan> {
    write::plan(src, edit, opts)
}

/// A top-level box: offset, header length, total size and type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxInfo {
    pub start: u64,
    pub header_len: u64,
    pub size: u64,
    pub typ: [u8; 4],
}

impl BoxInfo {
    pub fn end(&self) -> u64 {
        self.start.saturating_add(self.size)
    }
}

/// The top-level boxes of `src`, reading headers only. A truncated trailing
/// `mdat` (an interrupted download) is clamped to the end of the file; any other
/// box running past the end is an error.
pub fn top_level_boxes<R: Read + Seek + ?Sized>(src: &mut R) -> Result<Vec<BoxInfo>> {
    let len = src.seek(std::io::SeekFrom::End(0))?;
    write::top_level(src, len)
}
