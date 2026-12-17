//! Snapshot cache: memory in front of `CACHE_DIR/meta/*.json`.
//!
//! An entry is valid while the file's `(mtime, size)` still equals the stamp it was
//! made with: one `stat` per lookup, no hashing, no reading the file. A stale or
//! unreadable disk entry is simply re-parsed and overwritten.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use serde::{Deserialize, Serialize};

use crate::cachekey::Key;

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

    fn disk_path(&self, rel: &str) -> PathBuf {
        self.dir
            .join(format!("{}.json", Key::new("meta").str(rel).finish()))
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
        let bytes = fs::read(self.disk_path(rel)).ok()?;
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
        let dst = self.disk_path(rel);
        let tmp = dst.with_extension(format!("json.{}.tmp", std::process::id()));
        fs::write(&tmp, json)?;
        fs::rename(&tmp, &dst).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }
}

pub fn stamp_of(path: &Path) -> Result<Stamp, MetaError> {
    let meta = fs::metadata(path)?;
    Stamp::of(&meta).ok_or_else(|| MetaError::Io(io::Error::other("file has no usable mtime")))
}
