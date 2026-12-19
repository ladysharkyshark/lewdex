//! Keeps every on-disk cache bounded by the library.
//!
//! Cache entries are named after what they were made from (see
//! [`crate::cachekey`]), so an entry is current exactly when its name can be
//! derived from a file the index knows, as that file is now. Everything else
//! (entries for deleted, moved or edited files, for an old embedded-covers
//! setting, for an old key scheme) is an orphan, and [`run`] deletes it:
//!
//! * thumbnails and their failure markers in `CACHE_DIR/thumbs`;
//! * records in the metadata store (`CACHE_DIR/meta.bin`) of files the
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
    // Sidecar images aren't library files, but their thumbnails are current.
    let mut pictures = files.clone();
    pictures.extend(lib.sidecar_images());
    let thumbs_swept = thumbs.prune(&pictures);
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
        let tmp = crate::testutil::scratch();
        let dir = tmp.path();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("keep"), b"1").unwrap();
        fs::write(dir.join("drop"), b"123").unwrap();
        let swept = sweep_dir(dir, |name, _| name != "keep");
        assert_eq!(swept, Swept { files: 1, bytes: 3 });
        assert!(dir.join("keep").is_file());
        assert!(dir.join("sub").is_dir(), "directories are left alone");
    }

    /// A file `name` in `dir`, last modified `age` ago.
    fn aged(dir: &Path, name: &str, age: Duration) {
        let p = dir.join(name);
        fs::write(&p, b"x").unwrap();
        fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    struct Caches {
        _tmp: tempfile::TempDir,
        cache: std::path::PathBuf,
        lib: Library,
        thumbs: Thumbs,
        meta: MetaStore,
    }

    /// A library holding `files` (placeholder bytes) and empty caches.
    fn caches(files: &[&str]) -> Caches {
        let tmp = crate::testutil::scratch();
        let (media, cache) = (tmp.path().join("media"), tmp.path().join("cache"));
        fs::create_dir_all(media.join("pro")).unwrap();
        for rel in files {
            let p = media.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"x").unwrap();
        }
        let clock: std::sync::Arc<dyn crate::clock::Clock> =
            std::sync::Arc::new(crate::clock::SystemClock);
        let meta = MetaStore::new(&cache, std::sync::Arc::clone(&clock)).unwrap();
        let lib = Library::with_metadata(
            media,
            &clock,
            meta.cache(),
            crate::index::ScanRules::default(),
        )
        .unwrap();
        let thumbs = Thumbs::new(cache.join("thumbs"), true).unwrap();
        Caches {
            _tmp: tmp,
            cache,
            lib,
            thumbs,
            meta,
        }
    }

    /// Fills every cache with entries that belong to no indexed file, old
    /// enough to go, and returns a check of which of them are left.
    fn add_orphans(c: &Caches) -> impl Fn() -> [bool; 3] + '_ {
        use crate::meta::model::{Snapshot, Stamp};
        let stamp = Stamp {
            mtime_ns: 1,
            size: 1,
        };
        let records = c.meta.cache();
        records.put(
            "pro/gone.mp4",
            stamp,
            std::sync::Arc::new(Snapshot::default()),
        );
        aged(&c.cache.join("thumbs"), "orphan.jpg", ORPHAN_GRACE * 2);
        aged(&c.cache.join("staged"), "0123.img", ORPHAN_GRACE * 2);
        move || {
            [
                records.get("pro/gone.mp4").is_some(),
                c.cache.join("thumbs/orphan.jpg").exists(),
                c.cache.join("staged/0123.img").exists(),
            ]
        }
    }

    #[test]
    fn an_empty_library_prunes_nothing() {
        // What an unmounted media drive looks like.
        let c = caches(&[]);
        let left = add_orphans(&c);
        run(&c.lib, &c.thumbs, &c.meta);
        assert_eq!(left(), [true; 3]);
    }

    #[test]
    fn a_pass_drops_every_orphan_and_writes_the_store() {
        use crate::meta::model::{Snapshot, Stamp};
        let c = caches(&["pro/S/here.mp4"]);
        let stamp = Stamp {
            mtime_ns: 1,
            size: 1,
        };
        c.meta.cache().put(
            "pro/S/here.mp4",
            stamp,
            std::sync::Arc::new(Snapshot::default()),
        );
        let left = add_orphans(&c);
        // Recent orphans may belong to files the index hasn't caught up with.
        aged(&c.cache.join("thumbs"), "recent.jpg", ORPHAN_GRACE / 2);

        run(&c.lib, &c.thumbs, &c.meta);
        assert_eq!(left(), [false; 3]);
        assert!(c.meta.cache().get("pro/S/here.mp4").is_some());
        assert!(c.cache.join("thumbs/recent.jpg").exists());
        let stored = crate::meta::cache::MetaCache::open(
            c.cache.join(crate::meta::cache::FILE_NAME),
            std::sync::Arc::new(crate::clock::SystemClock),
        )
        .unwrap();
        assert!(stored.get("pro/S/here.mp4").is_some());
        assert!(stored.get("pro/gone.mp4").is_none());
    }

    #[test]
    fn a_pass_never_touches_the_state_dir() {
        let c = caches(&["pro/S/here.mp4"]);
        let left = add_orphans(&c);
        // Beside the cache, where the default `./state` sits next to `./cache`.
        let state = statedir::StateDir::open(c.cache.with_file_name("state")).unwrap();
        let auth = state.subdir("auth").unwrap();
        auth.write("users.json", b"[]").unwrap();
        state.write("sections.json", b"{}").unwrap();
        // Old enough to be pruned, were it a cache entry.
        fs::File::options()
            .write(true)
            .open(auth.path().join("users.json"))
            .unwrap()
            .set_modified(SystemTime::now() - ORPHAN_GRACE * 10)
            .unwrap();

        run(&c.lib, &c.thumbs, &c.meta);
        assert_eq!(left(), [false; 3], "the pass did run");
        assert_eq!(
            auth.read("users.json").unwrap().as_deref(),
            Some(&b"[]"[..])
        );
        assert_eq!(
            state.read("sections.json").unwrap().as_deref(),
            Some(&b"{}"[..])
        );
    }

    #[test]
    fn missing_directories_are_not_an_error() {
        let tmp = crate::testutil::scratch();
        assert_eq!(
            sweep_dir(&tmp.path().join("nope"), |_, _| true),
            Swept::default()
        );
        let mut total = Swept { files: 1, bytes: 2 };
        total += Swept { files: 3, bytes: 4 };
        assert_eq!(total, Swept { files: 4, bytes: 6 });
    }
}
