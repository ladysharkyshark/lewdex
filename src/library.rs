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
    index::{LibraryIndex, Page, PageRequest},
    meta::model::Stamp,
    tasks::library::IndexTasks,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const PRO: &str = "pro";
pub const AMATEUR: &str = "amateur";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Photo,
    Video,
}

impl Kind {
    pub fn from_path(path: &Path) -> Option<Kind> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "jpg" | "jpeg" | "png" | "webp" | "gif" | "avif" | "bmp" => Some(Kind::Photo),
            "mp4" | "m4v" | "webm" | "mkv" | "mov" | "avi" | "wmv" | "mpg" | "mpeg" => {
                Some(Kind::Video)
            }
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Photo => "Photo",
            Kind::Video => "Video",
        }
    }
}

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub name: String,
    /// Path relative to the media root, `/`-separated.
    pub rel: String,
    pub kind: Kind,
    pub size: u64,
    /// mtime and size when the index last saw it; `None` if the filesystem
    /// gives no usable mtime.
    pub stamp: Option<Stamp>,
}

#[derive(Clone, Debug)]
pub struct DirEntry {
    pub name: String,
    pub rel: String,
    /// Media files in this directory, recursively.
    pub count: usize,
    /// Relative path of a media file to use as the card thumbnail.
    pub cover: Option<String>,
    /// Newest date added inside, in nanoseconds since the Unix epoch.
    pub newest: Option<i64>,
    /// Total size of the media inside, recursively.
    pub total: u64,
}

pub struct Stats {
    pub items: usize,
    pub groups: usize,
}

pub struct Library {
    root: PathBuf,
    index: LibraryIndex,
}

impl Library {
    /// Creates the section folders if needed and pins the root to an absolute path.
    pub fn new(root: PathBuf, clock: &Arc<dyn Clock>) -> std::io::Result<Self> {
        std::fs::create_dir_all(root.join(PRO))?;
        std::fs::create_dir_all(root.join(AMATEUR))?;
        let root = root.canonicalize()?;
        tracing::debug!(path = %root.display(), "library initialized");
        let index = LibraryIndex::start(root.clone(), clock)?;
        Ok(Self { root, index })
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
        path.is_file().then_some((path, kind))
    }

    /// One page of a folder's contents; `None` if the folder isn't indexed.
    pub fn page(&self, rel: &str, request: &PageRequest) -> Option<Page> {
        self.safe_join(rel)?;
        self.index.page(rel.trim_matches('/'), request)
    }

    #[expect(
        dead_code,
        reason = "API for the metadata and search tracks, which land separately"
    )]
    /// The live index: file table, change feed and the hooks that update records.
    pub fn index(&self) -> &LibraryIndex {
        &self.index
    }

    pub fn siblings(&self, rel: &str) -> Option<Vec<FileEntry>> {
        self.safe_join(rel)?;
        self.index.siblings(rel.trim_matches('/'))
    }

    /// The index's background work, for the status panel.
    pub fn tasks(&self) -> &IndexTasks {
        self.index.tasks()
    }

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
