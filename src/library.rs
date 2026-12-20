//! Filesystem-backed catalogue. The directory layout *is* the database:
//!
//! ```text
//! media/
//!   pro/<Studio>/<Sub-studio>/.../<file>     studios nest to any depth
//!   amateur/<Person>/<file>                  one folder per person
//! ```
//!
//! A shared in-memory index serves listings, counts and covers.

use crate::{
    clock::Clock,
    index::{
        AddedSource, Change, FileId, FirstSeen, LibraryIndex, MetaState, Page, PageRequest,
        RecordUpdate, ScanRules, ScannedFile, Sidecar,
    },
    mediaid::worker::MediaIds,
    meta::{
        cache::MetaCache,
        model::Stamp,
        worker::{MetaChange, MetadataWorker},
    },
    tasks::library::IndexTasks,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    thread,
};

pub const PRO: &str = "pro";
pub const AMATEUR: &str = "amateur";

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    Photo,
    Video,
}

impl Kind {
    pub fn from_path(path: &Path) -> Option<Kind> {
        MediaType::of(path).map(MediaType::kind)
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Photo => "Photo",
            Kind::Video => "Video",
        }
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

/// A background pass that follows the catalogue's changes (see
/// [`Library::follow_metadata`], [`Library::follow_media_ids`]).
pub trait ChangeSink: Send + Sync {
    fn notify(&self, change: MetaChange);
}

impl ChangeSink for MetadataWorker {
    fn notify(&self, change: MetaChange) {
        MetadataWorker::notify(self, change);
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

/// Catalogue updates from the store's records for `ids` (paths without a
/// record go back to pending; their date added stays).
fn stored_updates(cache: &MetaCache, ids: Vec<(FileId, String)>) -> Vec<RecordUpdate> {
    ids.into_iter()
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

impl Library {
    /// Creates the section folders if needed, pins the root to an absolute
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
        std::fs::create_dir_all(root.join(PRO))?;
        std::fs::create_dir_all(root.join(AMATEUR))?;
        let root = root.canonicalize()?;
        tracing::debug!(path = %root.display(), "library initialized");
        let index = LibraryIndex::start_with(root.clone(), clock, added, rules)?;
        Ok(Self { root, index })
    }

    /// Keeps the catalogue and the background metadata pass in step, on two
    /// threads that stop once the library or the worker is dropped:
    ///
    /// * catalogue → worker: files added or changed on disk are queued for
    ///   reading (`Seen`), removed ones are dropped from the store (`Gone`);
    /// * store → catalogue: every record the store gains, changes or loses
    ///   updates the file's metadata and date added in the catalogue, so
    ///   sorting by release date and date added follows the pass.
    pub fn follow_metadata(self: &Arc<Self>, worker: &Arc<MetadataWorker>) -> std::io::Result<()> {
        let cache = Arc::clone(worker.cache());

        // Store → catalogue. Subscribe before the sweep, so nothing that
        // changes in between is missed (a repeat is harmless).
        let changed = cache.subscribe();
        let ids = self
            .index
            .with_files(|t| t.iter().map(|(id, r)| (id, r.rel.to_string())).collect());
        self.index.update_records(stored_updates(&cache, ids));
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
                    lib.index.update_records(stored_updates(&cache, ids));
                }
            })?;

        // Catalogue → worker.
        self.feed_changes("index-to-metadata", worker)
    }

    /// Keeps the background hashing pass in step with the catalogue: files
    /// added or changed on disk are queued for hashing, removed ones are
    /// dropped from the ID store. Stops once the library or the worker is
    /// dropped.
    pub fn follow_media_ids(self: &Arc<Self>, worker: &Arc<MediaIds>) -> std::io::Result<()> {
        self.feed_changes("index-to-media-ids", worker)
    }

    /// Sends every catalogue change `sink` needs to hear about, on a thread
    /// named `name`, until the library or the sink is dropped.
    fn feed_changes<S: ChangeSink + 'static>(
        self: &Arc<Self>,
        name: &str,
        sink: &Arc<S>,
    ) -> std::io::Result<()> {
        let (mut feed, mut known) = self.index.subscribe_with(|t| {
            t.iter()
                .map(|(id, r)| (id, (Arc::clone(&r.rel), r.stamp)))
                .collect::<HashMap<_, _>>()
        });
        let (lib, sink): (Weak<Library>, Weak<S>) = (Arc::downgrade(self), Arc::downgrade(sink));
        thread::Builder::new().name(name.into()).spawn(move || {
            while let Some(batch) = feed.blocking_recv() {
                let (Some(lib), Some(sink)) = (lib.upgrade(), sink.upgrade()) else {
                    break;
                };
                // Removals first: the hashing pass then finds a moved
                // file's old ID when the new path arrives in the same batch.
                let (gone, seen): (Vec<_>, Vec<_>) = lib
                    .changes_for_metadata(&batch.changes, &mut known)
                    .into_iter()
                    .partition(|c| matches!(c, MetaChange::Gone { .. }));
                for change in gone.into_iter().chain(seen) {
                    sink.notify(change);
                }
                // The removed ids are forgotten: they may be reused now.
                feed.ack(batch.generation);
            }
        })?;
        Ok(())
    }

    /// What the metadata pass needs to hear about a batch of catalogue
    /// changes. `known` maps the ids this follower has seen to their path
    /// and stamp; a `Changed` that leaves both alone (metadata or date added
    /// arriving from the store itself) is not sent back.
    fn changes_for_metadata(
        &self,
        changes: &[Change],
        known: &mut HashMap<FileId, (Arc<str>, Option<Stamp>)>,
    ) -> Vec<MetaChange> {
        let now: Vec<_> = self.index.with_files(|t| {
            changes
                .iter()
                .map(|c| match c {
                    Change::Added(id) | Change::Changed(id) => {
                        (*c, t.get(*id).map(|r| (Arc::clone(&r.rel), r.stamp)))
                    }
                    Change::Removed(_) => (*c, None),
                })
                .collect()
        });
        let mut out = Vec::new();
        for (change, current) in now {
            match change {
                Change::Added(id) | Change::Changed(id) => {
                    // Gone again in a later batch; its Removed follows.
                    let Some(current) = current else { continue };
                    if known.get(&id) == Some(&current) {
                        continue;
                    }
                    let rel = current.0.to_string();
                    known.insert(id, current);
                    if let Some(path) = self.safe_join(&rel) {
                        out.push(MetaChange::Seen { rel, path });
                    }
                }
                Change::Removed(id) => {
                    if let Some((rel, _)) = known.remove(&id) {
                        out.push(MetaChange::Gone {
                            rel: rel.to_string(),
                        });
                    }
                }
            }
        }
        out
    }

    /// Maps a URL-derived relative path onto disk. Rejects empty segments,
    /// anything starting with `.` (covers `.` and `..`, and hides dotfiles),
    /// and backslashes/NULs. Symlinks *inside* the library are followed on
    /// purpose: only the owner can create them.
    pub fn safe_join(&self, rel: &str) -> Option<PathBuf> {
        let mut path = self.root.clone();
        let rel = rel.trim_matches('/');
        if rel.is_empty() {
            return Some(path);
        }
        for part in rel.split('/') {
            if part.is_empty() || part.starts_with('.') || part.contains(['\\', '\0']) {
                tracing::debug!(path = %rel, "rejected unsafe path segment");
                return None;
            }
            path.push(part);
        }
        Some(path)
    }

    /// Resolves a servable media file: must sit under a known section, have a
    /// recognised extension, and exist.
    pub fn media_file(&self, rel: &str) -> Option<(PathBuf, Kind)> {
        let first = rel.trim_matches('/').split('/').next()?;
        if first != PRO && first != AMATEUR {
            return None;
        }
        let path = self.safe_join(rel)?;
        let kind = Kind::from_path(&path)?;
        if self.index.is_sidecar(rel.trim_matches('/')) {
            return None;
        }
        path.is_file().then_some((path, kind))
    }

    /// [`Library::media_file`] plus the file's current stamp. Always from a
    /// `stat`: the catalogue's stamp lags an edit until the watcher reports
    /// it, and a lagging stamp names thumbnails that were carried over.
    pub fn media_entry(&self, rel: &str) -> Option<(PathBuf, Kind, Stamp)> {
        let key = rel.trim_matches('/');
        let first = key.split('/').next()?;
        if first != PRO && first != AMATEUR {
            return None;
        }
        let path = self.safe_join(key)?;
        let kind = Kind::from_path(&path)?;
        if self.index.is_sidecar(key) {
            return None;
        }
        Some((path.clone(), kind, stat(&path)?))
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
}
