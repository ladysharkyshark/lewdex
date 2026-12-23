//! Filesystem-backed catalogue. The directory layout *is* the database:
//! each top-level folder with a `section.toml` is a section
//! ([`crate::sections::defs`]), and its type says what the folders in it
//! mean:
//!
//! ```text
//! media/
//!   <pro section>/<Studio>/<Sub-studio>/.../<file>   studios nest to any depth
//!   <amateur section>/<Person>/<file>                one folder per person
//! ```
//!
//! A shared in-memory index serves listings, counts and covers.

use crate::{
    clock::Clock,
    index::{
        AddedSource, FileId, FirstSeen, LibraryIndex, MetaState, Page, PageRequest, RecordUpdate,
        ScanRules, ScannedFile, Sidecar,
    },
    mediaid::{MediaId, store::IdStore, worker::IdSink},
    meta::{model::Stamp, records::MetaCache},
    tasks::library::IndexTasks,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    thread,
};

/// The sections tests use ([`crate::sections::defs::defs`]).
#[cfg(test)]
pub const PRO: &str = "pro";
#[cfg(test)]
pub const AMATEUR: &str = "amateur";

/// May a URL path segment name something in the library? Not if it is
/// empty or starts with `.` (covers `.` and `..`, and hides dotfiles), or
/// holds a backslash or a NUL.
pub fn safe_segment(part: &str) -> bool {
    !part.is_empty() && !part.starts_with('.') && !part.contains(['\\', '\0'])
}

/// `video` or `photo` in URLs (`?kind=`) and JSON; labels are the
/// messages.
#[derive(
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Debug,
    strum::EnumString,
    strum::IntoStaticStr,
    strum::EnumMessage,
    serde::Serialize,
    serde::Deserialize,
)]
#[strum(serialize_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[strum(message = "Photo")]
    Photo,
    #[strum(message = "Video")]
    Video,
}

impl Kind {
    pub fn from_path(path: &Path) -> Option<Kind> {
        MediaType::of(path).map(MediaType::kind)
    }

    pub fn label(self) -> &'static str {
        strum::EnumMessage::get_message(&self).unwrap_or_default()
    }
}

/// The file types the library serves, one per container family. The one
/// table of extensions: the scan, thumbnails, sidecars, the metadata pass
/// ([`crate::meta::format_for`]) and content IDs all go by it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum MediaType {
    Jpeg,
    Png,
    Webp,
    Avif,
    Gif,
    Bmp,
    /// MP4 and QuickTime (`.mov`): the same box structure.
    Mp4,
    /// Matroska and WebM.
    Matroska,
    Avi,
    /// Windows Media (`.wmv`).
    Asf,
    /// MPEG program stream (`.mpg`).
    Mpeg,
}

/// Extension (lowercase) to type. Photos come first, in the order a folder
/// cover or a video still is preferred when several fit.
const TYPES: [(&str, MediaType); 16] = [
    ("jpg", MediaType::Jpeg),
    ("jpeg", MediaType::Jpeg),
    ("png", MediaType::Png),
    ("webp", MediaType::Webp),
    ("avif", MediaType::Avif),
    ("gif", MediaType::Gif),
    ("bmp", MediaType::Bmp),
    ("mp4", MediaType::Mp4),
    ("m4v", MediaType::Mp4),
    ("mov", MediaType::Mp4),
    ("mkv", MediaType::Matroska),
    ("webm", MediaType::Matroska),
    ("avi", MediaType::Avi),
    ("wmv", MediaType::Asf),
    ("mpg", MediaType::Mpeg),
    ("mpeg", MediaType::Mpeg),
];

impl MediaType {
    /// By extension, ignoring case.
    pub fn of(path: &Path) -> Option<MediaType> {
        let ext = path.extension()?.to_str()?;
        TYPES
            .iter()
            .find(|(e, _)| e.eq_ignore_ascii_case(ext))
            .map(|(_, t)| *t)
    }

    /// Where `ext` comes in the table, ignoring case.
    pub fn position(ext: &str) -> Option<usize> {
        TYPES.iter().position(|(e, _)| e.eq_ignore_ascii_case(ext))
    }

    pub fn kind(self) -> Kind {
        match self {
            MediaType::Jpeg
            | MediaType::Png
            | MediaType::Webp
            | MediaType::Avif
            | MediaType::Gif
            | MediaType::Bmp => Kind::Photo,
            MediaType::Mp4
            | MediaType::Matroska
            | MediaType::Avi
            | MediaType::Asf
            | MediaType::Mpeg => Kind::Video,
        }
    }
}

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub name: String,
    /// Embedded title, trimmed; `None` while metadata is pending or when the
    /// file has no title.
    pub title: Option<String>,
    /// Path relative to the media root, `/`-separated.
    pub rel: String,
    pub kind: Kind,
    pub size: u64,
    /// mtime and size when the index last saw it; `None` if the filesystem
    /// gives no usable mtime.
    pub stamp: Option<Stamp>,
    /// Width and height as it shows (rotation applied), from the metadata
    /// pass; `None` until that has read it. Masonry cards take this shape
    /// before their picture loads.
    pub shape: Option<(u32, u32)>,
    /// The content ID ([`crate::index::FileRecord::content_id`]), which a
    /// user's watch history goes by; `None` until the hashing pass has read
    /// the file.
    pub content: Option<MediaId>,
}

impl FileEntry {
    /// What the UI calls the file: its title, else its file name.
    pub fn display_name(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Clone, Debug)]
pub struct DirEntry {
    pub name: String,
    pub rel: String,
    /// Media files in this directory, recursively.
    pub count: usize,
    /// What the card shows.
    pub cover: Option<CardThumb>,
    /// The shape of `cover` when it is a media file ([`FileEntry::shape`]).
    pub shape: Option<(u32, u32)>,
    /// Total size of the media inside, recursively.
    pub total: u64,
}

/// The picture of a folder card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CardThumb {
    /// A media file's thumbnail; its path relative to the media root.
    File(String),
    /// The `cover.*` image of this folder (relative to the media root).
    Folder(String),
}

impl CardThumb {
    /// The path its `/thumb` URL takes.
    pub fn rel(&self) -> &str {
        match self {
            CardThumb::File(rel) | CardThumb::Folder(rel) => rel,
        }
    }
}

#[cfg(test)]
pub struct Stats {
    pub items: usize,
    pub groups: usize,
}

/// Date added as the metadata store remembers it, else first seen now.
struct StoredAdded {
    cache: Arc<MetaCache>,
    fallback: FirstSeen,
}

impl AddedSource for StoredAdded {
    fn added(&self, file: &ScannedFile) -> i64 {
        self.cache
            .added(&file.rel)
            .map_or_else(|| self.fallback.added(file), crate::clock::unix_ns)
    }
}

/// Catalogue updates from the metadata store's records for `files` (paths
/// without a record go back to pending; their date added stays), and from
/// the content-ID store if given.
fn stored_updates(
    cache: &MetaCache,
    ids: Option<&IdStore>,
    files: Vec<(FileId, String)>,
) -> Vec<RecordUpdate> {
    files
        .into_iter()
        .map(|(id, rel)| {
            let record = cache.get(&rel);
            RecordUpdate {
                id,
                meta: Some(
                    record
                        .as_ref()
                        .map_or(MetaState::Pending, |r| r.state.clone()),
                ),
                added: record.map(|r| crate::clock::unix_ns(r.added)),
                content: ids.and_then(|ids| ids.get(&rel)),
            }
        })
        .collect()
}

/// A regular file's current stamp.
fn stat(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)?;
    Stamp::of(&meta)
}

pub struct Library {
    root: PathBuf,
    index: LibraryIndex,
}

/// The hashing pass's new IDs go into the catalogue's records.
impl IdSink for Library {
    fn ready(&self, rel: &str, _path: &Path, stamp: Stamp, id: MediaId) {
        let Some(file) = self.index.with_files(|t| t.id_of(rel)) else {
            return;
        };
        self.index.update_records(vec![RecordUpdate {
            id: file,
            meta: None,
            added: None,
            content: Some((stamp, id)),
        }]);
    }
}

impl Library {
    /// Pins the root to an absolute
    /// path and scans it. Dates added come from the metadata store, which
    /// remembers when it first saw each file: load it first, so the initial
    /// scan already sorts by the remembered dates.
    pub fn with_metadata(
        root: PathBuf,
        clock: &Arc<dyn Clock>,
        cache: &Arc<MetaCache>,
        rules: ScanRules,
    ) -> std::io::Result<Self> {
        let source = StoredAdded {
            cache: Arc::clone(cache),
            fallback: FirstSeen(Arc::clone(clock)),
        };
        Self::with_added(root, clock, Box::new(source), rules)
    }

    fn with_added(
        root: PathBuf,
        clock: &Arc<dyn Clock>,
        added: Box<dyn AddedSource>,
        rules: ScanRules,
    ) -> std::io::Result<Self> {
        let root = root.canonicalize()?;
        tracing::debug!(path = %root.display(), "library initialized");
        let index = LibraryIndex::start_with(root.clone(), clock, added, rules)?;
        Ok(Self { root, index })
    }

    /// Makes the catalogue's records carry what the stores know: their
    /// metadata, date added and content ID as stored now, then every record
    /// the metadata store gains, changes or loses (edits included), on a
    /// thread that stops once the library is dropped. New content IDs
    /// arrive through [`IdSink`].
    pub fn mirror_stores(
        self: &Arc<Self>,
        cache: &Arc<MetaCache>,
        ids: &IdStore,
    ) -> std::io::Result<()> {
        let cache = Arc::clone(cache);
        // Subscribe before the sweep, so nothing that changes in between is
        // missed (a repeat is harmless).
        let changed = cache.subscribe();
        let files = self
            .index
            .with_files(|t| t.iter().map(|(id, r)| (id, r.rel.to_string())).collect());
        self.index
            .update_records(stored_updates(&cache, Some(ids), files));
        let lib = Arc::downgrade(self);
        thread::Builder::new()
            .name("metadata-to-index".into())
            .spawn(move || {
                while let Ok(first) = changed.recv() {
                    let mut rels = vec![first];
                    rels.extend(changed.try_iter());
                    let Some(lib) = lib.upgrade() else { break };
                    let ids = lib.index.with_files(|t| {
                        rels.into_iter()
                            .filter_map(|rel| Some((t.id_of(&rel)?, rel)))
                            .collect()
                    });
                    lib.index.update_records(stored_updates(&cache, None, ids));
                }
            })?;
        Ok(())
    }

    /// The media root, canonical.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Maps a URL-derived relative path onto disk. Every segment must be
    /// [`safe_segment`]. Symlinks *inside* the library are followed on
    /// purpose: only the owner can create them.
    pub fn safe_join(&self, rel: &str) -> Option<PathBuf> {
        let mut path = self.root.clone();
        let rel = rel.trim_matches('/');
        if rel.is_empty() {
            return Some(path);
        }
        for part in rel.split('/') {
            if !safe_segment(part) {
                tracing::debug!(path = %rel, "rejected unsafe path segment");
                return None;
            }
            path.push(part);
        }
        Some(path)
    }

    /// Resolves a servable media file: it must sit inside a section, have a recognised extension, not be a sidecar, and
    /// exist. With its current stamp, always from a `stat`: the catalogue's
    /// lags an edit until the watcher reports it, and a lagging stamp names
    /// thumbnails that were carried over.
    pub fn media_file(&self, rel: &str) -> Option<(PathBuf, Kind, Stamp)> {
        let key = rel.trim_matches('/');
        if !key.contains('/')
            || crate::sections::defs::defs().of(key).is_none()
            || self.index.is_sidecar(key)
        {
            return None;
        }
        let path = self.safe_join(key)?;
        let kind = Kind::from_path(&path)?;
        let stamp = stat(&path)?;
        Some((path, kind, stamp))
    }

    /// The still image beside the video at `rel` (a same-name image)
    /// and its current stamp.
    pub fn video_still(&self, rel: &str) -> Option<(PathBuf, Stamp)> {
        let key = rel.trim_matches('/');
        let still = self.index.still_of(key)?;
        let path = self.safe_join(key)?.with_file_name(&*still.name);
        let stamp = stat(&path)?;
        Some((path, stamp))
    }

    /// The `cover.*` image of the folder at `rel` and its current stamp.
    pub fn folder_cover(&self, rel: &str) -> Option<(PathBuf, Stamp)> {
        let key = rel.trim_matches('/');
        let cover = self.index.folder_cover(key)?;
        let path = self.safe_join(key)?.join(&*cover.name);
        let stamp = stat(&path)?;
        Some((path, stamp))
    }

    /// Every folder's `cover.*` image as the photo it is, with its path on
    /// disk; the entry's `rel` is the folder's, which its thumbnail is asked
    /// for by.
    pub fn folder_covers(&self) -> Vec<(PathBuf, FileEntry)> {
        self.pictures(self.index.folder_covers(), |folder, _| folder.to_owned())
    }

    /// Every sidecar image (folder covers and video stills) as the photo it
    /// is, with its path on disk: what the thumbnail cache keeps besides
    /// [`Library::files`].
    pub fn sidecar_images(&self) -> Vec<(PathBuf, FileEntry)> {
        let mut all = self.folder_covers();
        all.extend(self.pictures(self.index.video_stills(), |folder, name| {
            if folder.is_empty() {
                name.to_owned()
            } else {
                format!("{folder}/{name}")
            }
        }));
        all
    }

    fn pictures(
        &self,
        found: Vec<(String, Sidecar)>,
        rel: impl Fn(&str, &str) -> String,
    ) -> Vec<(PathBuf, FileEntry)> {
        found
            .into_iter()
            .filter_map(|(folder, c)| {
                let path = self.safe_join(&folder)?.join(&*c.name);
                let entry = FileEntry {
                    rel: rel(&folder, &c.name),
                    name: c.name.into(),
                    title: None,
                    kind: Kind::Photo,
                    size: c.stamp.map_or(0, |s| s.size),
                    stamp: c.stamp,
                    shape: None,
                    content: None,
                };
                Some((path, entry))
            })
            .collect()
    }

    /// One page of a folder's contents; `None` if the folder isn't indexed.
    pub fn page(&self, rel: &str, request: &PageRequest) -> Option<Page> {
        self.safe_join(rel)?;
        self.index.page(rel.trim_matches('/'), request)
    }

    /// The live index: file table, change feed and the hooks that update records.
    pub fn index(&self) -> &LibraryIndex {
        &self.index
    }

    /// Up to `limit` other files in `rel`'s folder; see
    /// [`LibraryIndex::siblings`](crate::index::LibraryIndex::siblings).
    pub fn siblings(&self, rel: &str, limit: usize) -> Option<Vec<FileEntry>> {
        self.safe_join(rel)?;
        self.index.siblings(rel.trim_matches('/'), limit)
    }

    /// The index's background work, for the status panel.
    pub fn tasks(&self) -> &IndexTasks {
        self.index.tasks()
    }

    #[cfg(test)]
    pub fn stats(&self, section: &str) -> Stats {
        self.index.stats(section)
    }

    /// Every indexed media file with its path on disk (the same path
    /// [`Library::media_file`] resolves it to).
    pub fn files(&self) -> Vec<(PathBuf, FileEntry)> {
        self.index
            .files()
            .into_iter()
            .filter_map(|f| Some((self.safe_join(&f.rel)?, f)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_follow_the_extension_ignoring_case() {
        for (name, ty) in [
            ("a.MP4", Some(MediaType::Mp4)),
            ("a.mov", Some(MediaType::Mp4)),
            ("a.webm", Some(MediaType::Matroska)),
            ("a.JPEG", Some(MediaType::Jpeg)),
            ("a.avif", Some(MediaType::Avif)),
            ("a.mpg", Some(MediaType::Mpeg)),
            ("a.txt", None),
            ("noext", None),
        ] {
            assert_eq!(MediaType::of(Path::new(name)), ty, "{name}");
        }
        assert_eq!(Kind::from_path(Path::new("a.gif")), Some(Kind::Photo));
        assert_eq!(Kind::from_path(Path::new("a.wmv")), Some(Kind::Video));
        // Every photo comes before every video: the sidecar preference.
        let kinds: Vec<Kind> = TYPES.iter().map(|(_, t)| t.kind()).collect();
        assert!(kinds.is_sorted_by_key(|k| *k == Kind::Video));
    }

    #[test]
    fn records_carry_stored_content_ids_and_new_ones() {
        let dir = crate::testutil::scratch();
        let media = dir.path().join("media");
        for rel in ["pro/S/a.mp4", "pro/S/b.mp4"] {
            let path = media.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"x").unwrap();
        }
        let clock: Arc<dyn Clock> = Arc::new(crate::clock::SystemClock);
        let cache = Arc::new(
            MetaCache::open(
                dir.path().join(crate::meta::records::FILE_NAME),
                Arc::clone(&clock),
            )
            .unwrap(),
        );
        let lib = Arc::new(
            Library::with_metadata(media.clone(), &clock, &cache, ScanRules::default()).unwrap(),
        );
        let stamp = |rel: &str| stat(&media.join(rel)).unwrap();
        let content = |rel: &str| lib.index.with_files(|t| t.get(t.id_of(rel)?)?.content_id());
        // Known from before (a restart).
        let ids = IdStore::open(&dir.path().join("cache")).unwrap();
        ids.put("pro/S/a.mp4", stamp("pro/S/a.mp4"), MediaId([1; 16]));
        lib.mirror_stores(&cache, &ids).unwrap();
        assert_eq!(content("pro/S/a.mp4"), Some(MediaId([1; 16])));
        assert_eq!(content("pro/S/b.mp4"), None);

        // Found by the hashing pass.
        let b = stamp("pro/S/b.mp4");
        lib.ready("pro/S/b.mp4", Path::new(""), b, MediaId([2; 16]));
        assert_eq!(content("pro/S/b.mp4"), Some(MediaId([2; 16])));
        // For another version of the file: not its ID now.
        let older = Stamp {
            mtime_ns: b.mtime_ns - 1,
            ..b
        };
        lib.ready("pro/S/b.mp4", Path::new(""), older, MediaId([3; 16]));
        assert_eq!(content("pro/S/b.mp4"), None);
    }
}
