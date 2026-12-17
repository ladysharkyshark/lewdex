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
/// only change made to media data framing.
pub fn plan<R: Read + Seek>(src: &mut R, edit: &Edit, opts: &Options) -> Result<Plan> {
    write::plan(src, edit, opts)
}
