//! Matroska (`.mkv`, `.webm`): global tags, attachments and the Segment title.
//!
//! Reading: [`ebml::scan_file`] lists the Segment's children by walking element
//! headers only (Cluster bodies are skipped, so a multi-GB file costs a handful of
//! small reads). [`TagsRead`] collects the global tags, [`read_attachments`] lists
//! attachments without reading their data.
//!
//! Writing: [`plan`] produces the edited file as a [`Plan`]. Only SeekHead,
//! Tags, Attachments, Info (when the title is cleared) and Cues are rebuilt; every
//! other element, and every Cluster, is copied byte for byte. Each rebuilt element
//! is followed by a Void that absorbs later size changes, so once a file has been
//! padded, edits leave every other byte where it was ([`Plan::is_in_place`]).
//!
//! Tags: writes go to the global (no Track / Edition / Chapter / Attachment UID)
//! tag with `TargetTypeValue` 50, which is created when missing. Clearing a key
//! removes it from every global tag. Tags aimed at tracks, chapters and so on are
//! never changed.
//!
//! A typical file after an edit (every element is optional, and the order of
//! the file is kept):
//!
//! ```text
//! +------+----------------------------------------------------------------+
//! | EBML | Segment                                                        |
//! +------+----------+------+------+--------+------+------+---------+------+
//!        | SeekHead | Void | Info | Tracks | Tags | Void | Cluster | Cues |
//!        +----------+------+------+--------+------+------+---------+------+
//!          (1)        (2)    (3)             (1)    (2)    (4)       (5)
//!
//! (1) rebuilt: SeekHead, Tags, Attachments
//! (2) padding behind each rebuilt element, absorbing later size changes
//! (3) copied, or rebuilt without its Title when the title is cleared
//! (4) copied byte for byte, never read into memory
//! (5) copied, or rebuilt with updated positions when Clusters move
//! ```
//!
//! # Example
//!
//! The first edit of a file without room for tags moves the Clusters once;
//! the next one fits in the padding left behind and moves nothing.
//!
//! ```
//! use std::io::Cursor;
//!
//! use tagpatch::mkv::{self, Edit, NewAttachment, Options, TagsRead, ebml::id};
//!
//! # /// An element with a one-byte size field.
//! # fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
//! #     let mut v = id.to_vec();
//! #     v.push(0x80 | u8::try_from(body.len()).unwrap());
//! #     v.extend_from_slice(body);
//! #     v
//! # }
//! # fn main() -> tagpatch::Result<()> {
//! # let info = el(&[0x15, 0x49, 0xA9, 0x66], &el(&[0x2A, 0xD7, 0xB1], &[0x0F, 0x42, 0x40]));
//! # let cluster = el(&[0x1F, 0x43, 0xB6, 0x75], &el(&[0xE7], &[0]));
//! # let segment = [info, cluster].concat();
//! # let mut file = el(&[0x1A, 0x45, 0xDF, 0xA3], &el(&[0x42, 0x82], b"matroska"));
//! # file.extend([0x18, 0x53, 0x80, 0x67, 0x01, 0, 0, 0, 0, 0, 0]);
//! # file.push(u8::try_from(segment.len()).unwrap());
//! # file.extend(segment);
//! // `file` holds a small Matroska file: Info and one Cluster, no tags.
//! let mut edit = Edit::new();
//! edit.tags.set("TITLE", ["A title"]);
//! edit.add_attachment(NewAttachment {
//!     name: "notes.txt".into(),
//!     media_type: "text/plain".into(),
//!     description: None,
//!     data: b"hello".to_vec(),
//! });
//! let plan = mkv::plan(&mut Cursor::new(&file), &edit, &Options::default())?;
//! assert!(!plan.is_in_place()); // Tags and Attachments push the Cluster back
//! let mut out = Vec::new();
//! plan.write_to(&mut Cursor::new(&file), &mut out)?;
//!
//! // Read the result back.
//! let mut r = Cursor::new(&out);
//! let layout = mkv::scan_file(&mut r, out.len() as u64)?;
//! let mut tags = TagsRead::default();
//! for e in layout.children.iter().filter(|e| e.id == id::TAGS) {
//!     tags.add_tags_body(&mkv::ebml::read_body(&mut r, e, 1 << 20)?);
//! }
//! assert_eq!(tags.into_values()["TITLE"], ["A title"]);
//! let att = layout.children.iter().find(|e| e.id == id::ATTACHMENTS).unwrap();
//! let files = mkv::read_attachments(&mut r, *att)?.files;
//! let notes = files[0].as_ref().unwrap();
//! assert_eq!(notes.name, "notes.txt");
//! assert_eq!(mkv::read_file_data(&mut r, notes, 1 << 20)?.unwrap(), b"hello");
//!
//! // A second edit fits in the padding: nothing moves.
//! let mut edit = Edit::new();
//! edit.tags.set("TITLE", ["A longer title"]).set("ARTIST", ["Someone"]);
//! let plan = mkv::plan(&mut Cursor::new(&out), &edit, &Options::default())?;
//! assert!(plan.is_in_place());
//! # Ok(())
//! # }
//! ```

pub mod attach;
pub mod ebml;
pub mod tags;
mod write;

use std::fmt;
use std::io::{Read, Seek};

pub use attach::{AttFile, Attachments, NewAttachment, read_attachments, read_file_data};
pub use ebml::{Elem, Layout, scan_file};
pub use tags::{TagEdit, TagsRead};

use crate::{Plan, Result};

/// Picks the attachments an [`Edit`] removes.
type AttachmentFilter = Box<dyn Fn(&AttFile) -> bool>;

/// Everything one call to [`plan`] changes.
#[derive(Default)]
pub struct Edit {
    /// Changes to the global tags.
    pub tags: TagEdit,
    clear_segment_title: bool,
    remove_attachments: Option<AttachmentFilter>,
    add_attachments: Vec<NewAttachment>,
}

impl fmt::Debug for Edit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Edit")
            .field("tags", &self.tags)
            .field("clear_segment_title", &self.clear_segment_title)
            .field("remove_attachments", &self.remove_attachments.is_some())
            .field("add_attachments", &self.add_attachments)
            .finish()
    }
}

impl Edit {
    /// An edit that changes nothing.
    pub fn new() -> Edit {
        Edit::default()
    }

    /// Removes the `Title` from the Segment `Info`.
    pub fn clear_segment_title(&mut self) -> &mut Self {
        self.clear_segment_title = true;
        self
    }

    /// Removes every `AttachedFile` for which `f` returns true. Children of
    /// `Attachments` that cannot be parsed as an `AttachedFile` are always kept.
    pub fn remove_attachments(&mut self, f: impl Fn(&AttFile) -> bool + 'static) -> &mut Self {
        self.remove_attachments = Some(Box::new(f));
        self
    }

    /// Adds an attachment. New attachments come first in `Attachments`, in the
    /// order they were added, each with a fresh `FileUID`.
    pub fn add_attachment(&mut self, a: NewAttachment) -> &mut Self {
        self.add_attachments.push(a);
        self
    }

    /// Whether the edit changes nothing.
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty() && !self.clear_segment_title && !self.touches_attachments()
    }

    fn touches_attachments(&self) -> bool {
        self.remove_attachments.is_some() || !self.add_attachments.is_empty()
    }

    fn removes_attachment(&self, f: &AttFile) -> bool {
        self.remove_attachments.as_ref().is_some_and(|r| r(f))
    }
}

/// Tunables for [`plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Void padding added behind a rebuilt element that no longer fits where the
    /// old one was. At least 2 (the smallest Void element), at most
    /// [`MAX_PADDING`](crate::MAX_PADDING).
    pub padding: u64,
    /// Most bytes of element bodies (SeekHead, Info, Tags, Cues) read into
    /// memory by one call to [`plan`], all elements together.
    pub mem_limit: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            padding: 16 * 1024,
            mem_limit: 512 << 20,
        }
    }
}

/// Plans the result of applying `edit` to the Matroska file `src`.
///
/// Refuses files whose structure is damaged (truncated Segment, junk inside it),
/// files with more than one Segment and elements of unknown size other than
/// Clusters. A Cluster of unknown size is given its explicit size, which is the
/// only change made to media data framing. A CRC-32 of the whole Segment is
/// dropped, since it cannot survive any edit.
///
/// # Errors
///
/// * [`Error::Io`](crate::Error::Io) if reading `src` fails.
/// * [`Error::Malformed`](crate::Error::Malformed) if `src` is not a
///   Matroska file, is damaged (see [`Layout::damaged`]) or has more than one
///   Segment, or if an element that has to be read is larger than what is left
///   of [`Options::mem_limit`].
/// * [`Error::Unsupported`](crate::Error::Unsupported) if the file has more
///   than [`MAX_CHILDREN`](crate::MAX_CHILDREN) elements in one list.
/// * [`Error::InvalidEdit`](crate::Error::InvalidEdit) for a
///   [`NewAttachment`] without a name or media type, or [`Options::padding`]
///   out of range.
pub fn plan<R: Read + Seek>(src: &mut R, edit: &Edit, opts: &Options) -> Result<Plan> {
    write::plan(src, edit, opts)
}
