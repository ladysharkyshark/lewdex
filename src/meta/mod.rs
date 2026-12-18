//! File metadata: reading, editing, caching and the JSON API.
//!
//! Layout
//! * `model`      common `Metadata`, `FileInfo`, `Snapshot`, ...
//! * `normalize`  declarative per-format read priority / canonical write key
//! * `video`      MP4 and Matroska backends
//! * `photo`      JPEG / PNG backends (WebP / AVIF are stubs)
//! * `cover`      cover ingestion (transcode to WebP, animated detection)
//! * `cache`      the metadata store: one JSON document, a record per file
//! * `worker`     the background pass that fills it (the only reader of files)
//! * `derived`    studios, collections and folder performer, from paths
//! * `stage`      reflink-first staging of the working copy, block-level patching
//! * `store`      temp-file + atomic rename writes, optimistic concurrency (etag)
//! * `auth`       the seam where real authentication plugs in later
//! * `api`        routes

pub mod api;
pub mod auth;
pub mod cache;
pub mod cover;
pub mod derived;
pub mod model;
pub mod normalize;
pub mod photo;
pub mod stage;
pub mod store;
pub mod video;
pub mod worker;

use std::{fmt, io, path::Path};

use model::{
    Cover, CoverEdit, CoverEdits, CoverInfo, CoverSlot, Covers, FileInfo, Metadata, Snapshot,
};
use normalize::{Raw, Schema};

#[derive(Debug)]
pub enum MetaError {
    /// This file type has no metadata backend (or the backend is a stub).
    Unsupported(String),
    /// The file could not be parsed.
    Parse(String),
    /// The edit was rejected before touching the file.
    Invalid(String),
    /// The file changed since the client last looked.
    Conflict,
    /// The principal may not do this (editing disabled, or no permission).
    Forbidden,
    NotFound,
    /// Not enough free space to stage the edit; nothing was written.
    NoSpace(String),
    Io(io::Error),
    /// The background pass hasn't read this file (or this version of it) yet.
    Pending,
}

impl fmt::Display for MetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MetaError::Unsupported(s) => write!(f, "unsupported: {s}"),
            MetaError::Parse(s) => write!(f, "cannot read file: {s}"),
            MetaError::Invalid(s) => write!(f, "{s}"),
            MetaError::Conflict => write!(f, "the file changed on disk; reload and try again"),
            MetaError::Forbidden => write!(f, "editing is disabled"),
            MetaError::NotFound => write!(f, "not found"),
            MetaError::NoSpace(s) => write!(f, "not enough free disk space ({s})"),
            MetaError::Io(e) => write!(f, "i/o error: {e}"),
            MetaError::Pending => write!(f, "metadata pending; try again shortly"),
        }
    }
}

impl std::error::Error for MetaError {}

impl From<io::Error> for MetaError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::NotFound => MetaError::NotFound,
            io::ErrorKind::StorageFull => {
                MetaError::NoSpace("the disk filled up while writing".into())
            }
            _ => MetaError::Io(e),
        }
    }
}

impl From<tagpatch::Error> for MetaError {
    fn from(e: tagpatch::Error) -> Self {
        match e {
            tagpatch::Error::Io(e) => e.into(),
            tagpatch::Error::Malformed(s) => MetaError::Parse(s),
            tagpatch::Error::Unsupported(s) => MetaError::Unsupported(s),
            tagpatch::Error::InvalidEdit(s) => MetaError::Invalid(s),
        }
    }
}

/// What a backend extracts from a file in one pass.
pub struct Loaded {
    pub raw: Raw,
    pub info: FileInfo,
    /// The still.
    pub cover: Option<CoverInfo>,
    /// The animated preview.
    pub preview: Option<CoverInfo>,
}

/// One container / image format. Backends only translate between the file and
/// the neutral `Raw` map; priorities live in `schema()`.
pub trait Format: Send + Sync {
    fn schema(&self) -> &'static Schema;

    /// Whether the cover art can be edited for this format.
    fn supports_cover(&self) -> bool {
        false
    }

    fn load(&self, path: &Path) -> Result<Loaded, MetaError>;

    /// The pictures stored in the file.
    fn covers(&self, path: &Path) -> Result<Covers, MetaError>;

    /// The picture stored in `slot`.
    fn cover(&self, path: &Path, slot: CoverSlot) -> Result<Option<Cover>, MetaError> {
        self.covers(path).map(|c| c.take(slot))
    }

    /// Writes a complete, edited copy of `src` to `dst`, a path that does not
    /// exist yet. Must preserve every tag and stream it does not explicitly
    /// change, and must not modify `src`.
    ///
    /// Backends that plan their output (the video backends, through `tagpatch`)
    /// hand the plan to `stage.execute`, which patches a staged copy (a reflink
    /// where the filesystem has them) when nothing moves and writes the whole
    /// file otherwise. Backends that write the whole file themselves call
    /// `stage.ensure_space` first.
    fn save(
        &self,
        src: &Path,
        dst: &Path,
        writes: &[normalize::RawWrite],
        covers: &CoverEdits,
        stage: &stage::Stager,
    ) -> Result<(), MetaError>;
}

/// Picks a backend by extension. `None` means "no metadata support": the UI
/// still shows the file, just without an editor.
pub fn format_for(path: &Path) -> Option<&'static dyn Format> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => Some(&video::mp4::Mp4),
        "mkv" => Some(&video::mkv::Mkv),
        "jpg" | "jpeg" => Some(&photo::jpeg::Jpeg),
        "png" => Some(&photo::png::Png),
        "webp" => Some(&photo::webp::Webp),
        "avif" => Some(&photo::avif::Avif),
        _ => None,
    }
}

/// Whether `format_for(path)` can really be used. WebP and AVIF are declared
/// (so the dispatch table is complete) but not implemented yet; callers check
/// this instead of letting the `unimplemented!()` stubs panic.
pub fn is_implemented(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("mp4" | "m4v" | "mkv" | "jpg" | "jpeg" | "png")
    )
}

/// Reads and normalises a file. Only the background pass (`worker`) calls this.
pub fn read_snapshot(path: &Path) -> Result<Snapshot, MetaError> {
    let fmt = format_for(path)
        .filter(|_| is_implemented(path))
        .ok_or_else(|| MetaError::Unsupported("no metadata support for this file type".into()))?;
    let loaded = fmt.load(path)?;
    snapshot_of(fmt, path, loaded)
}

fn snapshot_of(fmt: &dyn Format, path: &Path, loaded: Loaded) -> Result<Snapshot, MetaError> {
    let n = normalize::read(fmt.schema(), &loaded.raw);
    let mut info = loaded.info;
    info.size = std::fs::metadata(path)?.len();
    Ok(Snapshot {
        metadata: n.metadata,
        provenance: n.provenance,
        info,
        cover: loaded.cover,
        preview: loaded.preview,
        write_targets: model::Field::ALL
            .into_iter()
            .filter_map(|f| fmt.schema().canonical(f).map(|k| (f, k.to_owned())))
            .collect(),
    })
}

/// Applies `wanted` (already sanitised) and `cover` to `src`, writing the result
/// to `dst`. Re-reads `dst` afterwards and fails if it does not say what we meant.
/// Returns the snapshot of `dst` from that verifying read, so callers need not
/// parse the file again.
#[cfg(test)]
pub fn write_edited(
    src: &Path,
    dst: &Path,
    wanted: &Metadata,
    covers: &CoverEdits,
    stage: &stage::Stager,
) -> Result<Snapshot, MetaError> {
    edit_file(src, dst, wanted, covers, stage).map(|e| e.snapshot)
}

/// A still must be static and a preview animated, so each lands in the
/// slot it is read back from.
fn check_slots(covers: &CoverEdits) -> Result<(), MetaError> {
    if let CoverEdit::Set(c) = &covers.still
        && c.is_animated()
    {
        return Err(MetaError::Invalid(
            "the cover must be a still image; an animated WebP is a preview".into(),
        ));
    }
    if let CoverEdit::Set(c) = &covers.preview
        && !c.is_animated()
    {
        return Err(MetaError::Invalid(
            "the preview must be an animated WebP".into(),
        ));
    }
    Ok(())
}

/// What [`edit_file`] read from the file before writing, and the result.
#[derive(Debug)]
pub struct FileEdit {
    pub before: Metadata,
    pub cover_before: Option<CoverInfo>,
    pub preview_before: Option<CoverInfo>,
    pub snapshot: Snapshot,
}

/// [`write_edited`], also returning what the file said before, for the
/// edit log.
pub fn edit_file(
    src: &Path,
    dst: &Path,
    wanted: &Metadata,
    covers: &CoverEdits,
    stage: &stage::Stager,
) -> Result<FileEdit, MetaError> {
    let fmt = format_for(src)
        .filter(|_| is_implemented(src))
        .ok_or_else(|| MetaError::Unsupported("no metadata support for this file type".into()))?;
    if !covers.is_keep() && !fmt.supports_cover() {
        return Err(MetaError::Invalid("this file type has no cover art".into()));
    }
    check_slots(covers)?;
    let before = fmt.load(src)?;
    let current = normalize::read(fmt.schema(), &before.raw).metadata;
    let writes = normalize::plan_writes(fmt.schema(), &current, wanted);
    fmt.save(src, dst, &writes, covers, stage)?;

    // Verify: the new file must parse and read back what we asked for.
    let after = fmt.load(dst)?;
    let got = normalize::read(fmt.schema(), &after.raw).metadata;
    let expect = normalize::expect_after(fmt.schema(), &current, wanted);
    if got != expect {
        return Err(MetaError::Parse(format!(
            "verification failed after write (expected {expect:?}, got {got:?})"
        )));
    }
    for (name, edit, was, now) in [
        ("cover", &covers.still, &before.cover, &after.cover),
        ("preview", &covers.preview, &before.preview, &after.preview),
    ] {
        match edit {
            CoverEdit::Keep if was != now => {
                return Err(MetaError::Parse(format!("{name} changed unexpectedly")));
            }
            CoverEdit::Remove if now.is_some() => {
                return Err(MetaError::Parse(format!("{name} was not removed")));
            }
            CoverEdit::Set(_) if now.is_none() => {
                return Err(MetaError::Parse(format!("{name} was not written")));
            }
            _ => {}
        }
    }
    let (cover_before, preview_before) = (before.cover.clone(), before.preview.clone());
    Ok(FileEdit {
        before: current,
        cover_before,
        preview_before,
        snapshot: snapshot_of(fmt, dst, after)?,
    })
}
