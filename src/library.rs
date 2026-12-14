//! Filesystem-backed catalogue. The directory layout *is* the database:
//!
//! ```text
//! media/
//!   pro/<Studio>/<Sub-studio>/.../<file>     studios nest to any depth
//!   amateur/<Person>/<file>                  one folder per person
//! ```
//!
//! Nothing is cached: every request reads the directory, so dropping files
//! into place is all it takes to publish them.

use std::path::{Path, PathBuf};

pub const PRO: &str = "pro";
pub const AMATEUR: &str = "amateur";

/// Guard against symlink loops when walking trees.
const MAX_DEPTH: u8 = 16;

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
}

#[derive(Clone, Debug)]
pub struct DirEntry {
    pub name: String,
    pub rel: String,
    /// Media files in this directory, recursively.
    pub count: usize,
    /// Relative path of a media file to use as the card thumbnail.
    pub cover: Option<String>,
}

#[derive(Default)]
pub struct Listing {
    pub dirs: Vec<DirEntry>,
    pub files: Vec<FileEntry>,
}

pub struct Stats {
    pub items: usize,
    pub groups: usize,
}

pub struct Library {
    root: PathBuf,
}

impl Library {
    /// Creates the section folders if needed and pins the root to an absolute path.
    pub fn new(root: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(root.join(PRO))?;
        std::fs::create_dir_all(root.join(AMATEUR))?;
        let root = root.canonicalize()?;
        tracing::debug!(path = %root.display(), "library initialized");
        Ok(Self { root })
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

    pub fn list(&self, rel: &str) -> Option<Listing> {
        let dir = self.safe_join(rel)?;
        let mut out = Listing::default();
        let rd = std::fs::read_dir(&dir)
            .map_err(|e| {
                tracing::debug!(path = %dir.display(), error = %e, "cannot list directory");
            })
            .ok()?;
        for entry in rd {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    tracing::warn!(path = %dir.display(), error = %e, "directory entry unreadable");
                    continue;
                }
            };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            // `metadata` (unlike `DirEntry::metadata`) follows symlinks.
            let Ok(meta) = std::fs::metadata(&path).map_err(|e| {
                tracing::warn!(path = %path.display(), error = %e, "cannot read entry metadata");
            }) else {
                continue;
            };
            let child = join_rel(rel, &name);
            if meta.is_dir() {
                let count = count_media(&path, 0);
                if count == 0 {
                    continue; // hide folders with nothing to show
                }
                let cover = find_cover(&path, &child, 0);
                out.dirs.push(DirEntry {
                    name,
                    rel: child,
                    count,
                    cover,
                });
            } else if let Some(kind) = Kind::from_path(&path) {
                out.files.push(FileEntry {
                    name,
                    rel: child,
                    kind,
                    size: meta.len(),
                });
            }
        }
        out.dirs.sort_by_cached_key(|d| d.name.to_lowercase());
        out.files.sort_by_cached_key(|f| f.name.to_lowercase());
        Some(out)
    }

    pub fn stats(&self, section: &str) -> Stats {
        let items = self.safe_join(section).map_or(0, |p| count_media(&p, 0));
        let groups = self.list(section).map_or(0, |l| l.dirs.len());
        Stats { items, groups }
    }
}

fn join_rel(parent: &str, name: &str) -> String {
    let parent = parent.trim_matches('/');
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn count_media(dir: &Path, depth: u8) -> usize {
    if depth > MAX_DEPTH {
        tracing::warn!(path = %dir.display(), depth, "media count depth limit reached");
        return 0;
    }
    let Ok(rd) = std::fs::read_dir(dir).map_err(|e| {
        tracing::warn!(path = %dir.display(), error = %e, "cannot count media in directory");
    }) else {
        return 0;
    };
    rd.filter_map(|result| match result {
        Ok(entry) => Some(entry),
        Err(e) => {
            tracing::warn!(path = %dir.display(), error = %e, "directory entry unreadable");
            None
        }
    })
    .map(|e| {
        if e.file_name().to_string_lossy().starts_with('.') {
            return 0;
        }
        let path = e.path();
        match std::fs::metadata(&path) {
            Ok(m) if m.is_dir() => count_media(&path, depth + 1),
            Ok(m) if m.is_file() && Kind::from_path(&path).is_some() => 1,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "cannot read entry metadata");
                0
            }
            _ => 0,
        }
    })
    .sum()
}

/// First media file in `dir` (by name), preferring files directly inside it,
/// then searching sub-folders in name order.
fn find_cover(dir: &Path, rel: &str, depth: u8) -> Option<String> {
    if depth > MAX_DEPTH {
        tracing::warn!(path = %dir.display(), depth, "cover search depth limit reached");
        return None;
    }
    let mut children: Vec<(String, std::fs::Metadata)> = Vec::new();
    let rd = std::fs::read_dir(dir)
        .map_err(|e| {
            tracing::warn!(path = %dir.display(), error = %e, "cannot search directory for cover");
        })
        .ok()?;
    for result in rd {
        let e = match result {
            Ok(e) => e,
            Err(err) => {
                tracing::warn!(path = %dir.display(), error = %err, "directory entry unreadable");
                continue;
            }
        };
        let Ok(name) = e.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        match std::fs::metadata(e.path()) {
            Ok(meta) => children.push((name, meta)),
            Err(err) => {
                tracing::warn!(path = %e.path().display(), error = %err, "cannot read cover candidate metadata")
            }
        }
    }
    children.sort_by_cached_key(|(n, _)| n.to_lowercase());

    for (name, meta) in &children {
        if meta.is_file() && Kind::from_path(Path::new(name)).is_some() {
            return Some(join_rel(rel, name));
        }
    }
    for (name, meta) in &children {
        if meta.is_dir()
            && let Some(found) = find_cover(&dir.join(name), &join_rel(rel, name), depth + 1)
        {
            return Some(found);
        }
    }
    None
}
