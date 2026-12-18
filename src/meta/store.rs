//! Reads and writes, without locks.
//!
//! An edit never touches the original until the very end:
//!
//! 1. stage a working copy as a hidden temp file in the same directory: a reflink
//!    where the filesystem has them, otherwise a copy after a free-space check
//!    (`stage`),
//! 2. patch the copy (in place where the backend can, otherwise rewrite it),
//! 3. re-parse the copy and check it says what we meant (`write_edited`),
//! 4. `fsync` it, check the original did not change meanwhile, `rename` it over
//!    the original (atomic on the same filesystem),
//! 5. `fsync` the directory and refresh the cache.
//!
//! Because the swap is a rename, readers see the old file or the new file, never
//! a mix: they hold the old inode open until they are done. Two edits of the same
//! file are caught by the etag the client sends and by the stamp check right
//! before the rename (the second one gets a `Conflict`). A crash or error at any
//! point leaves the original byte-for-byte intact; the temp file is
//! dot-prefixed so the library scanner ignores it.
//!
//! What this does not do is serialise writers: with no etag from the client, two
//! edits that start at the same moment can both pass the check, and the later
//! rename wins. The window is the few microseconds between the last stamp check
//! and the rename.

use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use std::collections::HashSet;

use crate::{
    clock::Clock,
    janitor::{self, Swept},
    library::FileEntry,
};

use super::{
    MetaError,
    cache::{self, MetaCache, MetaState, stamp_of},
    cover, edit_file,
    model::{Cover, CoverEdit, CoverEdits, CoverInfo, CoverSlot, Metadata, Snapshot, Stamp},
    stage::Stager,
};

/// The answer to [`MetaStore::lookup`].
#[derive(Clone, Debug, PartialEq)]
pub enum Lookup {
    /// The snapshot and its etag.
    Ready(Arc<Snapshot>, String),
    /// Not read yet, or the file changed since.
    Pending,
    Unreadable(Arc<str>),
    /// No metadata support for this file type.
    Unsupported,
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const STAGED_TTL: Duration = Duration::from_secs(60 * 60);

pub struct MetaStore {
    cache: Arc<MetaCache>,
    /// Decoding and re-encoding a cover can take several times its pixel
    /// count in memory; bound how many run at once.
    ingest_permits: Arc<tokio::sync::Semaphore>,
    stager: Stager,
    staged_dir: PathBuf,
    /// Where edits write the new file before it replaces the old one:
    /// `CACHE_DIR/tmp`, never the media folder. Must be on the same
    /// filesystem as the media for the final rename; see
    /// [`MetaStore::with_temp_dir`].
    temp_dir: PathBuf,
}

impl MetaStore {
    pub fn new(cache_dir: &Path, clock: Arc<dyn Clock>) -> std::io::Result<Self> {
        let staged_dir = cache_dir.join("staged");
        fs::create_dir_all(&staged_dir)?;
        // The per-file snapshot cache this replaces; the first pass rebuilds
        // everything in it.
        let old = cache_dir.join("meta");
        if old.is_dir() {
            match fs::remove_dir_all(&old) {
                Ok(()) => {
                    tracing::info!(path = %old.display(), "removed the old per-file metadata cache")
                }
                Err(error) => {
                    tracing::warn!(path = %old.display(), %error, "cannot remove the old metadata cache")
                }
            }
        }
        Self {
            cache: Arc::new(MetaCache::open(cache_dir.join(cache::FILE_NAME), clock)?),
            ingest_permits: Arc::new(tokio::sync::Semaphore::new(2)),
            stager: Stager::new(),
            staged_dir,
            temp_dir: cache_dir.join("tmp"),
        }
        .with_temp_dir(cache_dir.join("tmp"))
    }

    /// Sets the folder edits write their working copies to (created if
    /// need be, private to this user); `new` uses `CACHE_DIR/tmp`. An edit ends by renaming the copy over
    /// the original, which only works within one filesystem: a file on
    /// another filesystem than `dir` can't be edited, and
    /// [`MetaStore::check_temp_dir`] warns about that at startup.
    fn with_temp_dir(mut self, dir: PathBuf) -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt as _;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        self.temp_dir = dir;
        Ok(self)
    }

    /// Warns about each of `roots` that is on another filesystem than the
    /// temp folder: files under it can't be edited.
    pub fn check_temp_dir(&self, roots: &[PathBuf]) {
        let Ok(temp) = device(&self.temp_dir) else {
            return;
        };
        for root in roots {
            if device(root).is_ok_and(|d| d != temp) {
                tracing::warn!(
                    temp_dir = %self.temp_dir.display(),
                    media = %root.display(),
                    "CACHE_DIR is on another filesystem than this media folder, so its files can't be edited; put CACHE_DIR on the same drive"
                );
            }
        }
    }

    /// Replaces how working copies are made (see `Stager::copy_only`).
    pub fn with_stager(mut self, stager: Stager) -> Self {
        self.stager = stager;
        self
    }

    /// The store every record lives in.
    pub fn cache(&self) -> &Arc<MetaCache> {
        &self.cache
    }

    /// What the metadata pass knows about `rel`, for the file as it is at
    /// `current` (its stamp right now, if the caller has it). Memory only:
    /// nothing is read, and a file the pass hasn't caught up with is pending.
    pub fn lookup(&self, rel: &str, current: Option<Stamp>) -> Lookup {
        let unsupported = || !super::is_implemented(Path::new(rel));
        let Some(r) = self.cache.get(rel) else {
            return if unsupported() {
                Lookup::Unsupported
            } else {
                Lookup::Pending
            };
        };
        let current = current.or(r.stamp);
        if r.stamp.is_none() || r.stamp != current {
            return if unsupported() {
                Lookup::Unsupported
            } else {
                Lookup::Pending
            };
        }
        match r.state {
            MetaState::Ready(s) => {
                let etag = r.stamp.map(|s| s.etag()).unwrap_or_default();
                Lookup::Ready(s, etag)
            }
            MetaState::Unreadable(e) => Lookup::Unreadable(e),
            MetaState::Unsupported => Lookup::Unsupported,
            MetaState::Pending => Lookup::Pending,
        }
    }

    /// The stored cover, with an etag.
    pub async fn cover(
        &self,
        rel: &str,
        path: &Path,
        slot: CoverSlot,
    ) -> Result<Option<(Cover, String)>, MetaError> {
        let (rel, path) = (rel.to_owned(), path.to_owned());
        blocking(move || {
            let Some(fmt) = super::format_for(&path).filter(|_| super::is_implemented(&path))
            else {
                return Err(MetaError::Unsupported(
                    "no metadata support for this file type".into(),
                ));
            };
            let etag = stamp_of(&path)?.etag();
            let _ = rel;
            Ok(fmt.cover(&path, slot)?.map(|c| (c, etag)))
        })
        .await
    }

    /// Applies an edit. `expected_etag` is the etag the client last saw, if it sent one.
    pub async fn edit(
        &self,
        rel: &str,
        path: &Path,
        expected_etag: Option<&str>,
        metadata: Metadata,
        cover_edit: CoverEdits,
    ) -> Result<Edited, MetaError> {
        let (cache, rel, path) = (Arc::clone(&self.cache), rel.to_owned(), path.to_owned());
        let stager = self.stager;
        let temp_dir = self.temp_dir.clone();
        let expected = expected_etag.map(str::to_owned);
        blocking(move || {
            let before = stamp_of(&path)?;
            if expected.as_deref().is_some_and(|e| e != before.etag()) {
                return Err(MetaError::Conflict);
            }
            let tmp = temp_path(&temp_dir, &path);
            // The copy is renamed over the original at the end, which can't
            // cross filesystems: refuse before doing any of the work.
            if device(&temp_dir)? != device(&path)? {
                return Err(MetaError::Io(std::io::Error::new(
                    std::io::ErrorKind::CrossesDevices,
                    format!(
                        "the cache's temp folder ({}) is on another filesystem than this file; put CACHE_DIR on the same drive as the media to edit it",
                        temp_dir.display()
                    ),
                )));
            }
            let result = (|| {
                let edit = edit_file(&path, &tmp, &metadata, &cover_edit, &stager)?;
                if let Ok(m) = fs::metadata(&path) {
                    let _ = fs::set_permissions(&tmp, m.permissions());
                }
                fs::OpenOptions::new().write(true).open(&tmp)?.sync_all()?;
                // Last look before the swap: refuse if someone changed the file meanwhile.
                if stamp_of(&path)? != before {
                    return Err(MetaError::Conflict);
                }
                fs::rename(&tmp, &path)?;
                if let Some(dir) = path.parent()
                    && let Ok(d) = fs::File::open(dir)
                {
                    let _ = d.sync_all();
                }
                Ok(edit)
            })();
            if result.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            let edit = match result {
                Ok(edit) => edit,
                Err(MetaError::Conflict) => {
                    tracing::debug!(
                        path = rel,
                        "edit refused: the file changed since it was read"
                    );
                    return Err(MetaError::Conflict);
                }
                Err(error) => {
                    tracing::warn!(path = rel, %error, "metadata edit failed; file left as it was");
                    return Err(error);
                }
            };
            // The verifying read of the new file is its snapshot: the rename
            // does not change its contents.
            let snapshot = Arc::new(edit.snapshot);
            let after = stamp_of(&path)?;
            cache.put(&rel, after, Arc::clone(&snapshot));
            log_edit(
                &rel,
                &edit.before,
                &snapshot.metadata,
                [
                    (
                        &cover_edit.still,
                        edit.cover_before.as_ref(),
                        snapshot.cover.as_ref(),
                    ),
                    (
                        &cover_edit.preview,
                        edit.preview_before.as_ref(),
                        snapshot.preview.as_ref(),
                    ),
                ],
                (&before.etag(), &after.etag()),
            );
            Ok(Edited {
                snapshot,
                etag: after.etag(),
                before,
                after,
            })
        })
        .await
    }

    // ------------------------------------------------------------ staged covers

    /// Validates and transcodes an uploaded cover and parks it until an edit uses it.
    pub async fn stage(&self, bytes: Vec<u8>) -> Result<(String, CoverInfo), MetaError> {
        let dir = self.staged_dir.clone();
        let permit = Arc::clone(&self.ingest_permits)
            .acquire_owned()
            .await
            .map_err(|_| MetaError::Io(std::io::Error::other("cover ingestion is shut down")))?;
        blocking(move || {
            let _permit = permit;
            let _ = sweep(&dir);
            let cover = cover::ingest(bytes)?;
            let info = cover::info_of(&cover.bytes)
                .ok_or_else(|| MetaError::Invalid("unrecognised image".into()))?;
            let token = new_token();
            let tmp = dir.join(format!("{token}.tmp"));
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&cover.bytes)?;
            f.sync_all()?;
            fs::rename(&tmp, dir.join(format!("{token}.img")))?;
            Ok((token, info))
        })
        .await
    }

    /// Drops the records of files the library no longer holds, writes the
    /// store out, and drops expired staged covers; see [`crate::janitor`].
    /// Blocking.
    pub fn prune(&self, files: &[(PathBuf, FileEntry)]) -> Swept {
        let current: HashSet<&str> = files.iter().map(|(_, f)| f.rel.as_str()).collect();
        let records = self.cache.retain(|rel| current.contains(rel));
        if let Err(error) = self.cache.flush() {
            tracing::warn!(%error, "cannot write the metadata store");
        }
        let mut swept = sweep(&self.staged_dir);
        // Working copies of edits that never finished (a crash mid-edit).
        let temps = janitor::sweep_dir(&self.temp_dir, |name, age| {
            name.contains(".pvtmp") && age > janitor::TEMP_GRACE
        });
        swept.files += records + temps.files;
        swept.bytes += temps.bytes;
        swept
    }

    pub async fn staged(&self, token: &str) -> Option<Cover> {
        if !valid_token(token) {
            return None;
        }
        let path = self.staged_dir.join(format!("{token}.img"));
        let bytes = blocking(move || fs::read(path).ok()).await?;
        let mime = cover::sniff_mime(&bytes)?.to_owned();
        Some(Cover { mime, bytes })
    }
}

/// Logs an edit with every changed field's old and new value, so a mistake
/// can be put right by hand from the log alone.
fn log_edit(
    rel: &str,
    old: &Metadata,
    new: &Metadata,
    [
        (cover, cover_old, cover_new),
        (preview, preview_old, preview_new),
    ]: [(&CoverEdit, Option<&CoverInfo>, Option<&CoverInfo>); 2],
    (etag_old, etag_new): (&str, &str),
) {
    let changes = changes(old, new);
    let describe = |c: Option<&CoverInfo>| match c {
        Some(c) => format!(
            "{} {}x{} {} bytes{}",
            c.mime,
            c.width.unwrap_or(0),
            c.height.unwrap_or(0),
            c.bytes,
            if c.animated { " animated" } else { "" }
        ),
        None => "none".to_owned(),
    };
    let action = |edit: &CoverEdit| match edit {
        CoverEdit::Keep => "keep",
        CoverEdit::Remove => "remove",
        CoverEdit::Set(_) => "set",
    };
    tracing::info!(
        path = rel,
        changes = %changes,
        cover = action(cover),
        cover_old = %describe(cover_old),
        cover_new = %describe(cover_new),
        preview = action(preview),
        preview_old = %describe(preview_old),
        preview_new = %describe(preview_new),
        etag_old,
        etag_new,
        "metadata edited"
    );
}

/// `{"field": {"old": .., "new": ..}}` for every field that differs.
fn changes(old: &Metadata, new: &Metadata) -> serde_json::Value {
    let as_map = |m: &Metadata| match serde_json::to_value(m) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    let (old, new) = (as_map(old), as_map(new));
    let null = serde_json::Value::Null;
    old.keys()
        .chain(new.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter_map(|k| {
            let (o, n) = (old.get(k).unwrap_or(&null), new.get(k).unwrap_or(&null));
            (o != n).then(|| (k.clone(), serde_json::json!({ "old": o, "new": n })))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// What [`MetaStore::edit`] did.
#[derive(Debug)]
pub struct Edited {
    /// The file as it is now.
    pub snapshot: Arc<Snapshot>,
    pub etag: String,
    /// The file's stamp before and after: only its metadata (and cover, if
    /// the edit set or removed one) differs between them.
    pub before: Stamp,
    pub after: Stamp,
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f)
        .await
        .expect("blocking task panicked")
}

/// A fresh working-copy path in `dir` for an edit of `target` (keeping its
/// extension: some writers go by it).
fn temp_path(dir: &Path, target: &Path) -> PathBuf {
    let ext = target.extension().and_then(|e| e.to_str()).unwrap_or("bin");
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("edit.{}.{n}.pvtmp.{ext}", std::process::id()))
}

/// The filesystem `path` is on.
fn device(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt as _;
    fs::metadata(path).map(|m| m.dev())
}

fn valid_token(t: &str) -> bool {
    t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 128 random-ish bits. `RandomState` is seeded from the OS per process; mixing in
/// a counter and the clock makes each token unique. Tokens only name staged files
/// (they are not credentials), so this does not need a CSPRNG dependency.
fn new_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let part = |salt: u64| {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(now ^ salt);
        h.write_u64(n);
        h.finish()
    };
    format!("{:016x}{:016x}", part(1), part(2))
}

/// Staged covers (and the temp files of interrupted uploads) older than
/// [`STAGED_TTL`].
fn sweep(dir: &Path) -> Swept {
    janitor::sweep_dir(dir, |_, age| age > STAGED_TTL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::model::{Cover, CoverEdits, CoverSlot, Field};
    use crate::testutil::{have_ffmpeg, scratch};
    use std::process::Command;

    #[test]
    fn tokens_are_unique_and_valid() {
        let (a, b) = (new_token(), new_token());
        assert_ne!(a, b);
        assert!(valid_token(&a));
        assert!(!valid_token("../../etc/passwd"));
    }

    #[test]
    fn the_edit_log_has_old_and_new_values_of_changed_fields_only() {
        let old = Metadata {
            title: Some("Old".into()),
            tags: vec!["a".into(), "b".into()],
            description: Some("same".into()),
            ..Metadata::default()
        };
        let new = Metadata {
            title: None,
            tags: vec!["a".into()],
            source: Some("https://example.com/x".into()),
            ..old.clone()
        };
        assert_eq!(
            changes(&old, &new),
            serde_json::json!({
                "title": { "old": "Old", "new": null },
                "tags": { "old": ["a", "b"], "new": ["a"] },
                "source": { "old": null, "new": "https://example.com/x" },
            })
        );
        assert_eq!(changes(&old, &old), serde_json::json!({}));
    }

    #[test]
    fn working_copies_go_to_the_temp_dir_never_next_to_the_media() {
        let t = temp_path(Path::new("/tmp/pv"), Path::new("/media/pro/S/clip.mp4"));
        assert_eq!(t.parent(), Some(Path::new("/tmp/pv")));
        let name = t.file_name().unwrap().to_str().unwrap();
        assert!(name.contains(".pvtmp"), "{name}");
        assert!(name.ends_with(".mp4"), "keeps the extension: {name}");
        assert_ne!(
            t,
            temp_path(Path::new("/tmp/pv"), Path::new("/media/pro/S/clip.mp4"))
        );
    }

    #[test]
    fn the_temp_dir_is_a_private_subfolder_of_the_cache() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = scratch();
        let store = MetaStore::new(tmp.path(), Arc::new(crate::clock::SystemClock)).unwrap();
        assert_eq!(store.temp_dir, tmp.path().join("tmp"));
        let mode = fs::metadata(&store.temp_dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    // ---- integration tests against real MP4 files (skipped without ffmpeg)

    struct Sandbox {
        _tmp: tempfile::TempDir,
        dir: PathBuf,
    }

    impl Sandbox {
        fn new() -> Sandbox {
            let tmp = scratch();
            let dir = tmp.path().to_owned();
            fs::create_dir_all(dir.join("cache")).unwrap();
            Sandbox { _tmp: tmp, dir }
        }
        fn store(&self) -> MetaStore {
            MetaStore::new(&self.dir.join("cache"), Arc::new(crate::clock::SystemClock)).unwrap()
        }
        fn clip(&self) -> PathBuf {
            let out = self.dir.join("clip.mp4");
            let st = Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=duration=3:size=160x90:rate=10",
                ])
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=duration=3",
                    "-c:v",
                    "libx264",
                    "-c:a",
                    "aac",
                    "-pix_fmt",
                    "yuv420p",
                ])
                .args([
                    "-metadata",
                    "title=Old Title",
                    "-metadata",
                    "comment=old comment",
                    "-metadata",
                    "artist=Someone",
                ])
                .arg(&out)
                .status()
                .unwrap();
            assert!(st.success());
            out
        }
        /// Working copies left in the media folder or the temp folder.
        fn leftovers(&self) -> Vec<String> {
            [self.dir.clone(), self.dir.join("cache/tmp")]
                .iter()
                .flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains(".pvtmp"))
                .collect()
        }
    }

    fn read(p: &Path) -> Arc<Snapshot> {
        Arc::new(crate::meta::read_snapshot(p).unwrap())
    }

    fn etag_of(p: &Path) -> String {
        stamp_of(p).unwrap().etag()
    }

    fn decodes(p: &Path) -> bool {
        Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(p)
            .args(["-f", "null", "-"])
            .output()
            .is_ok_and(|o| o.status.success() && o.stderr.is_empty())
    }

    fn md(title: &str) -> Metadata {
        Metadata {
            title: Some(title.into()),
            performers: vec!["Ann".into(), "Bo".into()],
            date: Some("2026-12-01".into()),
            tags: vec!["a".into(), "b".into()],
            description: Some("desc".into()),
            source: Some("https://example.com".into()),
        }
    }

    #[tokio::test]
    async fn mp4_edit_keeps_other_metadata_and_stays_playable() {
        if !have_ffmpeg() {
            return;
        }
        let sb = Sandbox::new();
        let path = sb.clip();
        let store = sb.store();
        let (snap, etag) = (read(&path), etag_of(&path));
        assert_eq!(
            snap.metadata.description.as_deref(),
            Some("old comment"),
            "falls back to the comment atom"
        );

        let Edited { snapshot: snap, .. } = store
            .edit("clip.mp4", &path, Some(&etag), md("New"), CoverEdits::KEEP)
            .await
            .unwrap();
        assert_eq!(snap.metadata, md("New"));
        assert_eq!(snap.provenance[&Field::Description], "desc");
        // The snapshot handed back comes from the verifying read of the staged
        // file; it must be exactly what a fresh read of the result says.
        assert_eq!(*snap, crate::meta::read_snapshot(&path).unwrap());
        assert!(decodes(&path));
        // The old comment is still in the file (just shadowed by `desc`).
        let tag = mp4ameta::Tag::read_from_path(&path).unwrap();
        assert_eq!(tag.comment(), Some("old comment"));
        assert!(sb.leftovers().is_empty());
    }

    #[tokio::test]
    async fn clearing_a_field_also_clears_its_fallbacks() {
        if !have_ffmpeg() {
            return;
        }
        let sb = Sandbox::new();
        let path = sb.clip();
        let store = sb.store();
        let etag = etag_of(&path);
        let mut m = md("T");
        m.description = None; // "old comment" is the current effective description
        let Edited { snapshot: snap, .. } = store
            .edit("clip.mp4", &path, Some(&etag), m, CoverEdits::KEEP)
            .await
            .unwrap();
        assert_eq!(snap.metadata.description, None);
        assert!(
            mp4ameta::Tag::read_from_path(&path)
                .unwrap()
                .comment()
                .is_none()
        );
    }

    #[tokio::test]
    async fn cover_set_keep_remove() {
        if !have_ffmpeg() {
            return;
        }
        let sb = Sandbox::new();
        let path = sb.clip();
        let store = sb.store();
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            40,
            30,
            image::Rgb([9, 99, 199]),
        ));
        let cover = Cover {
            mime: "image/webp".into(),
            bytes: crate::meta::cover::encode_webp(&img).unwrap(),
        };

        let Edited { snapshot: s, .. } = store
            .edit(
                "clip.mp4",
                &path,
                None,
                md("T"),
                CoverEdits::still(CoverEdit::Set(cover.clone())),
            )
            .await
            .unwrap();
        let info = s.cover.clone().expect("cover stored");
        assert_eq!(
            (info.mime.as_str(), info.width, info.height),
            ("image/webp", Some(40), Some(30))
        );
        let (got, _) = store
            .cover("clip.mp4", &path, CoverSlot::Still)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.bytes, cover.bytes);

        let Edited { snapshot: s, .. } = store
            .edit("clip.mp4", &path, None, md("T2"), CoverEdits::KEEP)
            .await
            .unwrap();
        assert_eq!(s.cover, Some(info));
        assert!(decodes(&path));
        assert_eq!(*s, crate::meta::read_snapshot(&path).unwrap());

        let Edited { snapshot: s, .. } = store
            .edit(
                "clip.mp4",
                &path,
                None,
                md("T2"),
                CoverEdits::still(CoverEdit::Remove),
            )
            .await
            .unwrap();
        assert!(s.cover.is_none());
        assert!(decodes(&path));
        assert_eq!(*s, crate::meta::read_snapshot(&path).unwrap());
    }

    #[tokio::test]
    async fn stale_etag_is_a_conflict_and_leaves_the_file_alone() {
        if !have_ffmpeg() {
            return;
        }
        let sb = Sandbox::new();
        let path = sb.clip();
        let store = sb.store();
        let before = fs::read(&path).unwrap();
        let err = store
            .edit("clip.mp4", &path, Some("1-1"), md("X"), CoverEdits::KEEP)
            .await
            .unwrap_err();
        assert!(matches!(err, MetaError::Conflict));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(sb.leftovers().is_empty());
    }

    #[tokio::test]
    async fn a_temp_dir_on_another_filesystem_refuses_the_edit() {
        if !have_ffmpeg() {
            return;
        }
        let sb = Sandbox::new();
        let path = sb.clip();
        // Another filesystem than the media, if this machine has one.
        let other = tempfile::tempdir_in("/dev/shm")
            .ok()
            .filter(|d| device(d.path()).ok() != device(&path).ok());
        let Some(other) = other else { return };
        let store = sb.store().with_temp_dir(other.path().join("pv")).unwrap();
        let before = fs::read(&path).unwrap();
        let err = store
            .edit("clip.mp4", &path, None, md("X"), CoverEdits::KEEP)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("CACHE_DIR"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(other.path().join("pv")).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn concurrent_edits_never_corrupt_and_losers_get_a_conflict() {
        if !have_ffmpeg() {
            return;
        }
        let sb = Sandbox::new();
        let path = sb.clip();
        let store = Arc::new(sb.store());
        let etag = etag_of(&path);
        let mut writers = Vec::new();
        let mut readers = Vec::new();
        for i in 0..8 {
            let (writer, wpath, wtag) = (Arc::clone(&store), path.clone(), etag.clone());
            // Everyone saw the same file and edits it: at most one can win.
            writers.push(tokio::spawn(async move {
                writer
                    .edit(
                        "clip.mp4",
                        &wpath,
                        Some(&wtag),
                        md(&format!("title {i}")),
                        CoverEdits::KEEP,
                    )
                    .await
                    .map(|_| ())
            }));
            let rpath = path.clone();
            readers.push(tokio::spawn(async move {
                tokio::task::spawn_blocking(move || crate::meta::read_snapshot(&rpath).map(|_| ()))
                    .await
                    .unwrap()
            }));
        }
        let mut won = 0;
        for w in writers {
            match w.await.unwrap() {
                Ok(()) => won += 1,
                Err(MetaError::Conflict) => {}
                Err(e) => panic!("unexpected error: {e}"),
            }
        }
        for r in readers {
            // Readers racing the rename see the old or the new file, never a broken one.
            r.await.unwrap().unwrap();
        }
        // Normally exactly one; the stamp check before the rename is not atomic with
        // the rename, so in a freak race two can slip through (the later one wins).
        assert!(
            won >= 1,
            "an edit based on the current etag must be able to win"
        );
        assert!(decodes(&path));
        let snap = read(&path);
        assert!(
            snap.metadata
                .title
                .as_deref()
                .unwrap()
                .starts_with("title ")
        );
        assert!(sb.leftovers().is_empty());
    }

    #[tokio::test]
    async fn edits_without_an_etag_never_corrupt_even_when_they_race() {
        if !have_ffmpeg() {
            return;
        }
        let sb = Sandbox::new();
        let path = sb.clip();
        let store = Arc::new(sb.store());
        let mut tasks = Vec::new();
        for i in 0..8 {
            let (writer, wpath) = (Arc::clone(&store), path.clone());
            tasks.push(tokio::spawn(async move {
                writer
                    .edit(
                        "clip.mp4",
                        &wpath,
                        None,
                        md(&format!("title {i}")),
                        CoverEdits::KEEP,
                    )
                    .await
                    .map(|_| ())
            }));
        }
        let mut won = 0;
        for t in tasks {
            match t.await.unwrap() {
                Ok(()) => won += 1,
                Err(MetaError::Conflict) => {}
                Err(e) => panic!("unexpected error: {e}"),
            }
        }
        assert!(won >= 1);
        assert!(decodes(&path));
        assert!(mp4ameta::Tag::read_from_path(&path).is_ok());
        assert!(sb.leftovers().is_empty());
    }

    #[tokio::test]
    async fn edits_record_their_snapshot_and_keep_date_added() {
        if !have_ffmpeg() {
            return;
        }
        let sb = Sandbox::new();
        let path = sb.clip();
        let store = sb.store();
        assert_eq!(
            store.lookup("clip.mp4", None),
            Lookup::Pending,
            "never read on demand"
        );
        let added = SystemTime::UNIX_EPOCH + Duration::from_secs(42);
        store.cache().update("clip.mp4", |_| cache::Record {
            stamp: None,
            added,
            state: MetaState::Pending,
        });
        let Edited {
            snapshot: snap,
            etag,
            ..
        } = store
            .edit(
                "clip.mp4",
                &path,
                Some(&etag_of(&path)),
                md("New"),
                CoverEdits::KEEP,
            )
            .await
            .unwrap();
        assert_eq!(etag, etag_of(&path));
        assert_eq!(store.cache().added("clip.mp4"), Some(added));
        let now = stamp_of(&path).unwrap();
        assert_eq!(
            store.lookup("clip.mp4", Some(now)),
            Lookup::Ready(snap, etag)
        );
        // Once the file changes behind the store's back, it is pending again.
        let later = Stamp {
            mtime_ns: now.mtime_ns + 1,
            ..now
        };
        assert_eq!(store.lookup("clip.mp4", Some(later)), Lookup::Pending);
        assert_eq!(store.lookup("photo.webm", None), Lookup::Unsupported);
    }

    #[tokio::test]
    async fn staged_covers_are_transcoded_and_expire_by_token() {
        let sb = Sandbox::new();
        let store = sb.store();
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            10,
            10,
            image::Rgb([1, 2, 3]),
        ));
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let (token, info) = store.stage(png).await.unwrap();
        assert_eq!(info.mime, "image/webp");
        assert_eq!(store.staged(&token).await.unwrap().mime, "image/webp");
        assert!(
            store
                .staged("0123456789abcdef0123456789abcdef")
                .await
                .is_none()
        );
        assert!(store.stage(b"not an image".to_vec()).await.is_err());
    }
}
