//! The hashing pass: keeps the [`IdStore`] in step with the library.
//!
//! [`IdPass`] runs on the [`pass`](crate::pass) engine ([`MediaIds`]), which
//! follows the catalogue: changes go first, the catalogue's first batch
//! behind them. For every file it
//!
//! 1. stats it, and stops if the store already has an ID for that stamp, so a
//!    restart only hashes what is new or changed;
//! 2. takes the ID of a file that vanished lately with the same stamp (a
//!    rename or move), without reading anything;
//! 3. otherwise hashes the payload, and records the ID only if the file still
//!    has the stamp it had before the read.
//!
//! A removal is applied the moment it arrives, ahead of anything queued, so
//! a renamed file finds its old ID.
//!
//! [`IdPass::ensure`] hashes one file right away, on the caller's thread,
//! for someone who needs its ID now.

use std::{
    borrow::Cow,
    collections::HashSet,
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use futures_util::future::BoxFuture;

use crate::{
    meta::{model::Stamp, worker::FileStat},
    pass::{Committed, Engine, File, Pass, Why},
    tasks::TaskId,
};

use super::{MediaId, payload, store::IdStore};

/// The hashing pass's id in the status panel.
pub const TASK_ID: TaskId = TaskId("media-ids");

/// How often the store is written while the pass is busy.
const FLUSH_EVERY: Duration = Duration::from_secs(60);

/// Where IDs come from. The real one is [`FsHasher`]; tests count calls.
pub trait Hasher: Send + Sync {
    fn hash(&self, path: &Path) -> io::Result<MediaId>;

    fn stamp(&self, path: &Path) -> io::Result<Stamp> {
        FileStat::of(path).map(|s| s.stamp)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FsHasher;

impl Hasher for FsHasher {
    fn hash(&self, path: &Path) -> io::Result<MediaId> {
        payload::hash_file(path)
    }
}

/// Told about every file the pass has just found an ID for (hashed, or
/// carried over from a moved file), and every file [`IdPass::ensure`]
/// returns an ID for: what later passes keyed by content ID start from.
pub trait IdSink: Send + Sync {
    fn ready(&self, rel: &str, path: &Path, stamp: Stamp, id: MediaId);
}

/// The hashing pass, running.
pub type MediaIds = Engine<IdPass>;

pub struct IdPass {
    store: Arc<IdStore>,
    hasher: Arc<dyn Hasher>,
    sink: Option<Arc<dyn IdSink>>,
    /// Bytes hashed since the pass last went idle, for the panel.
    bytes: AtomicU64,
}

impl IdPass {
    pub fn new(
        store: Arc<IdStore>,
        hasher: Arc<dyn Hasher>,
        sink: Option<Arc<dyn IdSink>>,
    ) -> Self {
        Self {
            store,
            hasher,
            sink,
            bytes: AtomicU64::new(0),
        }
    }

    pub fn store(&self) -> &Arc<IdStore> {
        &self.store
    }

    /// The ID of `rel` as it is on disk now, hashing it on this thread if
    /// the pass hasn't got to it yet (or it changed since). Blocking; slow
    /// for a large file that isn't hashed yet.
    pub fn ensure(&self, rel: &str, path: &Path) -> io::Result<MediaId> {
        let stamp = self.hasher.stamp(path)?;
        if let Some(id) = self.store.id_of(rel, Some(stamp)) {
            self.hand_off(rel, path, stamp, id);
            return Ok(id);
        }
        let id = match self.store.adopt(stamp) {
            Some(id) => id,
            None => self.hasher.hash(path)?,
        };
        if self.hasher.stamp(path)? != stamp {
            return Err(io::Error::other("the file changed while it was hashed"));
        }
        self.store.put(rel, stamp, id);
        self.hand_off(rel, path, stamp, id);
        Ok(id)
    }

    fn hand_off(&self, rel: &str, path: &Path, stamp: Stamp, id: MediaId) {
        if let Some(sink) = &self.sink {
            sink.ready(rel, path, stamp, id);
        }
    }

    /// Brings `rel`'s ID up to date; false if the file could not be read.
    fn refresh(&self, rel: &str, path: &Path) -> bool {
        let stamp = match self.hasher.stamp(path) {
            Ok(s) => s,
            // Its removal (or the next startup) drops the record.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
            Err(error) => {
                tracing::warn!(path = rel, %error, "cannot stat file for its media ID");
                return false;
            }
        };
        if self.store.id_of(rel, Some(stamp)).is_some() {
            return true;
        }
        if let Some(id) = self.store.adopt(stamp) {
            tracing::debug!(path = rel, "media ID carried over from a moved file");
            self.store.put(rel, stamp, id);
            self.hand_off(rel, path, stamp, id);
            return true;
        }
        let id = match self.hasher.hash(path) {
            Ok(id) => id,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return true,
            Err(error) => {
                tracing::warn!(path = rel, %error, "cannot hash file");
                return false;
            }
        };
        self.bytes.fetch_add(stamp.size, Ordering::Relaxed);
        if self.hasher.stamp(path).is_ok_and(|s| s == stamp) {
            self.store.put(rel, stamp, id);
            self.hand_off(rel, path, stamp, id);
        } else {
            // Its change event brings it back.
            tracing::debug!(path = rel, "file changed while it was hashed; discarded");
        }
        true
    }
}

impl std::fmt::Debug for IdPass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdPass")
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

impl Pass for IdPass {
    type Job = File;
    type Key = String;
    /// Whether the file could be read.
    type Done = bool;

    const ID: TaskId = TASK_ID;
    /// Nothing to retry by hand: a file is hashed again when it changes.
    const TRIGGERABLE: bool = false;
    const FAILED: (&'static str, &'static str, &'static str) =
        ("file", "files", "could not be read");

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Content IDs")
    }

    fn detail(&self) -> Option<String> {
        let bytes = self.bytes.load(Ordering::Relaxed);
        let files = self.store.len();
        Some(if bytes > 0 {
            format!("{files} files known; {} hashed this run", human(bytes))
        } else {
            format!("{files} files known")
        })
    }

    fn key(job: &File) -> String {
        job.rel.clone()
    }

    fn wanted(&self, file: File, _why: Why) -> impl IntoIterator<Item = File> {
        Some(file)
    }

    fn run(self: Arc<Self>, job: File) -> BoxFuture<'static, bool> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || self.refresh(&job.rel, &job.path))
                .await
                .unwrap_or(false)
        })
    }

    fn commit(&self, read: bool) -> Committed {
        if read {
            Committed::Ok
        } else {
            Committed::Failed
        }
    }

    fn gone(&self, rel: &str) {
        self.store.remove(rel);
    }

    fn prune(&self, keep: &HashSet<&str>) {
        let dropped = self.store.retain(|rel| keep.contains(rel));
        if dropped > 0 {
            tracing::info!(
                files = dropped,
                "dropped media IDs of files no longer in the library"
            );
        }
    }

    fn flush(&self) -> Duration {
        match self.store.flush() {
            Ok(Some(bytes)) => tracing::debug!(bytes, "media ID store written"),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "cannot write the media ID store"),
        }
        FLUSH_EVERY
    }

    fn finished(&self) {
        self.bytes.store(0, Ordering::Relaxed);
    }
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut n = bytes as f64;
    let mut unit = 0;
    while n >= 1024.0 && unit + 1 < UNITS.len() {
        n /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{n:.1} {}", UNITS[unit])
    }
}
