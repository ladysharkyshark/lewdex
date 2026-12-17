//! Keeps every on-disk cache bounded by the library.
//!
//! Cache entries are named after what they were made from (see
//! [`crate::cachekey`]), so an entry is current exactly when its name can be
//! derived from a file the index knows, as that file is now. Everything else
//! (entries for deleted, moved or edited files, for an old embedded-covers
//! setting, for an old key scheme) is an orphan, and [`run`] deletes it:
//!
//! * thumbnails and their failure markers in `CACHE_DIR/thumbs`;
//! * records in the metadata store (`CACHE_DIR/meta.json`) of files the
//!   library no longer holds (the store is then written out);
//! * staged cover uploads in `CACHE_DIR/staged` older than their TTL;
//! * temp files left behind by a crash.
//!
//! An orphan is only deleted once it is [`ORPHAN_GRACE`] old: the index can
//! lag behind the disk (watcher events are batched; on NFS/SMB they may only
//! arrive with the hourly reconciliation), and a thumbnail just made for a
//! file the index hasn't caught up with yet should not go.
//!
//! An empty index prunes nothing: that is what an unmounted media drive looks
//! like, and it should not wipe the cache.

use std::{
    fs, io,
    path::Path,
    time::{Duration, SystemTime},
};

use crate::{library::Library, meta::store::MetaStore, thumbs::Thumbs};

/// How often [`run`] is scheduled.
pub const EVERY: Duration = Duration::from_secs(60 * 60);
/// Minimum age of an orphan before it is deleted.
pub const ORPHAN_GRACE: Duration = Duration::from_secs(2 * 60 * 60);
/// Minimum age of a temp file before it is considered abandoned.
pub const TEMP_GRACE: Duration = Duration::from_secs(60 * 60);

/// What one directory sweep removed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Swept {
    pub files: usize,
    pub bytes: u64,
}

impl std::ops::AddAssign for Swept {
    fn add_assign(&mut self, other: Swept) {
        self.files += other.files;
        self.bytes += other.bytes;
    }
}

/// One pass over every cache. Blocking: run it off the async workers.
pub fn run(lib: &Library, thumbs: &Thumbs, meta: &MetaStore) {
    let files = lib.files();
    if files.is_empty() {
        tracing::info!("library is empty (media drive not mounted?); not pruning caches");
        return;
    }
    let thumbs_swept = thumbs.prune(&files);
    let meta_swept = meta.prune(&files);
    tracing::info!(
        files = files.len(),
        thumbnails_removed = thumbs_swept.files,
        thumbnail_bytes = thumbs_swept.bytes,
        metadata_removed = meta_swept.files,
        metadata_bytes = meta_swept.bytes,
        "caches pruned"
    );
}

/// Deletes the regular files in `dir` for which `doomed(name, age)` is true;
/// `age` is the time since the file was last modified. Errors are logged and
/// skipped: pruning is best effort.
pub fn sweep_dir(dir: &Path, doomed: impl Fn(&str, Duration) -> bool) -> Swept {
    let mut swept = Swept::default();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::warn!(path = %dir.display(), error = %e, "cannot list cache directory");
            }
            return swept;
        }
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let age = meta
            .modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .unwrap_or_default();
        if !doomed(&name, age) {
            continue;
        }
        let path = entry.path();
        match fs::remove_file(&path) {
            Ok(()) => {
                swept.files += 1;
                swept.bytes += meta.len();
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::debug!(path = %path.display(), error = %e, "cannot remove cache file");
            }
        }
    }
    swept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweeps_only_what_is_doomed() {
        let dir = std::env::temp_dir().join(format!("pornvault-janitor-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("keep"), b"1").unwrap();
        fs::write(dir.join("drop"), b"123").unwrap();
        let swept = sweep_dir(&dir, |name, _| name != "keep");
        assert_eq!(swept, Swept { files: 1, bytes: 3 });
        assert!(dir.join("keep").is_file());
        assert!(dir.join("sub").is_dir(), "directories are left alone");
        let _ = fs::remove_dir_all(&dir);
    }
}
