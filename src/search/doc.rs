//! What the index reads: one [`SearchDoc`] per file, borrowed from a
//! [`RecordSource`]. The index never stores text of its own beyond the term
//! dictionary and facet labels, so tests can feed plain structs and the app
//! feeds its file table.

use std::{fmt::Debug, hash::Hash, time::Duration};

use crate::{index::FileId, library::Kind};

/// An id the index can key postings by and put into a cursor.
///
/// The app uses the catalogue's [`FileId`]; tests may use plain `u32`.
pub trait DocId: Copy + Ord + Hash + Debug + Send + Sync + 'static {
    fn file_id(self) -> FileId;
}

impl DocId for u32 {
    fn file_id(self) -> FileId {
        FileId(self)
    }
}

impl DocId for FileId {
    fn file_id(self) -> FileId {
        self
    }
}

/// Everything search needs to know about one file. Path-derived values
/// (studio chain, collection chain, folder performer) are filled in by the
/// source; nothing here is written back anywhere.
#[derive(Clone, Debug)]
pub struct SearchDoc<'a> {
    pub kind: Kind,
    /// The section's folder name: who may see the file.
    pub section: &'a str,
    /// The file name with its extension, as on disk.
    pub filename: &'a str,
    pub title: Option<&'a str>,
    /// Width and height as it shows ([`crate::library::FileEntry::shape`]).
    pub shape: Option<(u32, u32)>,
    /// `None` for photos and until the metadata has been read.
    pub duration: Option<Duration>,
    /// Folder performer first (`amateur/<Person>`), then metadata performers.
    pub performers: Vec<&'a str>,
    /// Parent studios, outermost first (`pro/<Studio>/<Sub>/...`).
    pub studios: Vec<&'a str>,
    /// Collections under an amateur person, outermost first.
    pub collections: Vec<&'a str>,
    pub tags: Vec<&'a str>,
    pub description: Option<&'a str>,
    /// Release date: `YYYY`, `YYYY-MM`, `YYYY-MM-DD` or RFC 3339.
    pub date: Option<&'a str>,
    /// Date added, in any unit that orders correctly (the app uses Unix ns).
    pub added: i64,
    pub size: u64,
    /// Collation key of the title, else the file name
    /// ([`crate::text::SortKey`] bytes).
    pub name_key: &'a [u8],
    /// Collation key of the file name.
    pub filename_key: &'a [u8],
}

/// Where the index gets documents from when it needs their text: phrase
/// checks, nucleo matching, sorting and highlighting.
pub trait RecordSource {
    type Id: DocId;
    fn doc(&self, id: Self::Id) -> Option<SearchDoc<'_>>;

    /// What sorting needs of a file: the same values as [`RecordSource::doc`]
    /// gives, which sources can usually hand out without building a whole
    /// document.
    fn sort_fields(&self, id: Self::Id) -> Option<SortFields<'_>> {
        self.doc(id).map(|d| SortFields {
            name_key: d.name_key,
            filename_key: d.filename_key,
            added: d.added,
            size: d.size,
            duration: d.duration,
        })
    }
}

/// The sort keys of one file; see [`RecordSource::sort_fields`].
#[derive(Clone, Copy, Debug)]
pub struct SortFields<'a> {
    pub name_key: &'a [u8],
    pub filename_key: &'a [u8],
    pub added: i64,
    pub size: u64,
    pub duration: Option<Duration>,
}

/// Searchable fields. A posting records which of them a term occurs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Field {
    Title,
    Performers,
    Studios,
    Collections,
    Tags,
    Filename,
    Description,
}

impl Field {
    pub const ALL: [Field; 7] = [
        Field::Title,
        Field::Performers,
        Field::Studios,
        Field::Collections,
        Field::Tags,
        Field::Filename,
        Field::Description,
    ];

    pub const fn bit(self) -> FieldMask {
        FieldMask(1 << self as u8)
    }

    /// Short fields are what nucleo looks at (abbreviations like `jdoe`).
    pub const fn is_short(self) -> bool {
        matches!(self, Field::Title | Field::Performers | Field::Filename)
    }
}

/// A set of [`Field`]s.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FieldMask(pub u8);

impl FieldMask {
    pub fn contains(self, f: Field) -> bool {
        self.0 & f.bit().0 != 0
    }
    pub fn fields(self) -> impl Iterator<Item = Field> {
        Field::ALL.into_iter().filter(move |&f| self.contains(f))
    }
}

impl std::ops::BitOr for FieldMask {
    type Output = FieldMask;
    fn bitor(self, rhs: FieldMask) -> FieldMask {
        FieldMask(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for FieldMask {
    fn bitor_assign(&mut self, rhs: FieldMask) {
        self.0 |= rhs.0;
    }
}

impl<'a> SearchDoc<'a> {
    /// Every (field, text) pair, in field order.
    pub fn texts(&self) -> impl Iterator<Item = (Field, &'a str)> + use<'a> {
        let mut out = Vec::with_capacity(
            3 + self.performers.len()
                + self.studios.len()
                + self.collections.len()
                + self.tags.len(),
        );
        out.extend(self.title.map(|s| (Field::Title, s)));
        out.extend(self.performers.iter().map(|&s| (Field::Performers, s)));
        out.extend(self.studios.iter().map(|&s| (Field::Studios, s)));
        out.extend(self.collections.iter().map(|&s| (Field::Collections, s)));
        out.extend(self.tags.iter().map(|&s| (Field::Tags, s)));
        out.push((Field::Filename, self.filename));
        out.extend(self.description.map(|s| (Field::Description, s)));
        out.into_iter()
    }
}
