//! Snapshot cache: memory in front of `CACHE_DIR/meta/*.json`.
//!
//! An entry is valid while the file's `(mtime, size)` still equals the stamp it was
//! made with: one `stat` per lookup, no hashing, no reading the file. A stale or
//! unreadable disk entry is simply re-parsed and overwritten.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use serde::{Deserialize, Serialize};

use crate::{
    cachekey::Key,
    janitor::{self, Swept},
};

use super::{
    MetaError,
    model::{Snapshot, Stamp},
    read_snapshot,
};

/// Bump whenever `Snapshot` or any schema changes meaning.
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct DiskEntry {
    version: u32,
    rel: String,
    stamp: Stamp,
    snapshot: Snapshot,
}

#[derive(Clone)]
struct Entry {
    stamp: Stamp,
    snapshot: Arc<Snapshot>,
}

pub struct MetaCache {
    dir: PathBuf,
    mem: RwLock<HashMap<String, Entry>>,
}

impl MetaCache {
    pub fn new(dir: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            mem: RwLock::default(),
        })
    }

    fn disk_path(&self, rel: &str, stamp: Stamp) -> PathBuf {
        self.dir.join(disk_name(rel, stamp))
    }

    /// Drops every entry, in memory and on disk, that isn't for one of
    /// `current` (relative path and stamp) as it is now; see [`crate::janitor`].
    pub fn prune(&self, current: &HashMap<String, Stamp>) -> Swept {
        self.mem
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|rel, e| current.get(rel) == Some(&e.stamp));
        let names: HashSet<String> = current
            .iter()
            .map(|(rel, stamp)| disk_name(rel, *stamp))
            .collect();
        janitor::sweep_dir(&self.dir, |name, age| {
            if name.ends_with(".tmp") {
                age > janitor::TEMP_GRACE
            } else {
                !names.contains(name) && age > janitor::ORPHAN_GRACE
            }
        })
    }

    /// Returns the snapshot for `path` (blocking: stat, maybe a disk read, maybe a parse).
    pub fn get(&self, rel: &str, path: &Path) -> Result<(Arc<Snapshot>, Stamp), MetaError> {
        let stamp = stamp_of(path)?;
        if let Some(e) = self.mem.read().unwrap_or_else(|e| e.into_inner()).get(rel)
            && e.stamp == stamp
        {
            return Ok((Arc::clone(&e.snapshot), stamp));
        }
        if let Some(snapshot) = self.load_disk(rel, stamp) {
            let snapshot = Arc::new(snapshot);
            self.remember(rel, stamp, Arc::clone(&snapshot));
            return Ok((snapshot, stamp));
        }
        let snapshot = Arc::new(read_snapshot(path)?);
        self.put(rel, stamp, Arc::clone(&snapshot));
        Ok((snapshot, stamp))
    }

    pub fn put(&self, rel: &str, stamp: Stamp, snapshot: Arc<Snapshot>) {
        self.remember(rel, stamp, Arc::clone(&snapshot));
        if let Err(e) = self.store_disk(rel, stamp, &snapshot) {
            tracing::warn!(path = rel, error = %e, "cannot write metadata cache entry");
        }
    }

    fn remember(&self, rel: &str, stamp: Stamp, snapshot: Arc<Snapshot>) {
        self.mem
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(rel.to_owned(), Entry { stamp, snapshot });
    }

    fn load_disk(&self, rel: &str, stamp: Stamp) -> Option<Snapshot> {
        let bytes = fs::read(self.disk_path(rel, stamp)).ok()?;
        let e: DiskEntry = serde_json::from_slice(&bytes).ok()?;
        (e.version == VERSION && e.rel == rel && e.stamp == stamp).then_some(e.snapshot)
    }

    fn store_disk(&self, rel: &str, stamp: Stamp, snapshot: &Snapshot) -> io::Result<()> {
        let json = serde_json::to_vec(&DiskEntry {
            version: VERSION,
            rel: rel.to_owned(),
            stamp,
            snapshot: snapshot.clone(),
        })
        .map_err(io::Error::other)?;
        let dst = self.disk_path(rel, stamp);
        let tmp = dst.with_extension(format!("json.{}.tmp", std::process::id()));
        fs::write(&tmp, json)?;
        fs::rename(&tmp, &dst).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }
}

/// A snapshot is only valid for one version of a file, so the stamp is part
/// of the name: an edited file's old entry is an orphan the janitor removes.
fn disk_name(rel: &str, stamp: Stamp) -> String {
    let key = Key::new("meta")
        .str(rel)
        .i64(stamp.mtime_ns)
        .u64(stamp.size);
    format!("{}.json", key.finish())
}

pub fn stamp_of(path: &Path) -> Result<Stamp, MetaError> {
    let meta = fs::metadata(path)?;
    Stamp::of(&meta).ok_or_else(|| MetaError::Io(io::Error::other("file has no usable mtime")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn prune_drops_entries_of_gone_or_changed_files() {
        let dir = std::env::temp_dir().join(format!("pornvault-metacache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cache = MetaCache::new(dir.clone()).unwrap();
        let s = |n| Stamp {
            mtime_ns: n,
            size: 10,
        };
        let snap = Arc::new(Snapshot::default());
        cache.put("pro/a.mp4", s(1), Arc::clone(&snap));
        cache.put("pro/b.mp4", s(1), Arc::clone(&snap)); // edited since: now s(2)
        cache.put("pro/gone.mp4", s(1), Arc::clone(&snap));
        // Disk entries are only removed once they are old enough.
        let long_ago = SystemTime::now() - Duration::from_secs(3 * 60 * 60);
        for e in fs::read_dir(&dir).unwrap() {
            fs::File::options()
                .write(true)
                .open(e.unwrap().path())
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }

        let current = HashMap::from([
            ("pro/a.mp4".to_owned(), s(1)),
            ("pro/b.mp4".to_owned(), s(2)),
        ]);
        let swept = cache.prune(&current);
        assert_eq!(swept.files, 2);
        assert!(cache.load_disk("pro/a.mp4", s(1)).is_some());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let mem = cache.mem.read().unwrap();
        assert_eq!(mem.keys().collect::<Vec<_>>(), ["pro/a.mp4"]);
        drop(mem);
        let _ = fs::remove_dir_all(&dir);
    }
}
