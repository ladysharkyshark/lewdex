//! The "Similarity features" pass: keeps the [`FeatureStore`] in step with the
//! library.
//!
//! [`FeaturePass`] runs on the [`pass`](crate::pass) engine ([`Features`]).
//! It takes its files from the content-ID pass, which hands over every file
//! it has just found an ID for ([`IdSink`]). It also follows the catalogue:
//! with its first batch (and a replay of it when the pass is triggered from
//! the status panel) it walks every file whose ID has no signature yet.
//! Hand-offs go ahead of the walk.
//!
//! Each file is extracted under one of the still-thumbnail slots, at
//! [`Priority::Background`], so a thumbnail someone is waiting for always
//! goes first; at most `jobs` (`SIMFEAT_JOBS`) of those slots are held at
//! once. A file is skipped if its ID already has a signature or failed less
//! than [`FAILURE_MEMORY`](super::store::FAILURE_MEMORY) ago, and a result
//! is dropped if the file changed while it was read (its new ID comes back
//! through the hand-off).
//!
//! New signatures reach readers through [`FeatureStore::publish`]: when the
//! pass goes idle, and every [`PUBLISH_EVERY`] while it is busy, so the
//! recommender's caches aren't thrown away for every single file.

use parking_lot::Mutex;
use std::{
    borrow::Cow,
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use futures_util::future::BoxFuture;

use super::{
    extract::{ExtractError, Extractor},
    store::FeatureStore,
};
use crate::{
    clock::Clock,
    library::Kind,
    mediaid::{MediaId, store::IdStore, worker::IdSink},
    meta::{model::Stamp, worker::FileStat},
    pass::{Committed, Engine, File, Pass, Why},
    slots::{Priority, Slots},
    tasks::TaskId,
};

/// The pass's id in the status panel.
pub const TASK_ID: TaskId = TaskId("similarity");

/// How often new signatures are published while the pass is busy.
pub const PUBLISH_EVERY: Duration = Duration::from_secs(30);

/// One file to extract.
#[derive(Debug, Clone)]
pub struct Job {
    path: PathBuf,
    stamp: Stamp,
    id: MediaId,
    kind: Kind,
}

/// How a file's stamp is read. The real one stats; tests can change files.
pub type StatFn = Arc<dyn Fn(&Path) -> Option<Stamp> + Send + Sync>;

pub fn stat_file() -> StatFn {
    Arc::new(|p| FileStat::of(p).ok().map(|s| s.stamp))
}

/// The "Similarity features" pass, running; at most `SIMFEAT_JOBS` jobs at
/// once.
pub type Features = Engine<FeaturePass>;

/// Extracts signatures into the [`FeatureStore`].
pub struct FeaturePass {
    store: Arc<FeatureStore>,
    ids: Arc<IdStore>,
    extractor: Arc<dyn Extractor>,
    /// Shared with the still thumbnails, taken at background priority.
    slots: Arc<Slots>,
    clock: Arc<dyn Clock>,
    stat: StatFn,
    /// IDs being extracted, so a duplicate file waits for the first.
    running: Mutex<HashSet<MediaId>>,
}

impl std::fmt::Debug for FeaturePass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeaturePass")
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

impl FeaturePass {
    pub fn new(
        store: Arc<FeatureStore>,
        ids: Arc<IdStore>,
        extractor: Arc<dyn Extractor>,
        slots: Arc<Slots>,
        clock: Arc<dyn Clock>,
        stat: StatFn,
    ) -> Self {
        Self {
            store,
            ids,
            extractor,
            slots,
            clock,
            stat,
            running: Mutex::default(),
        }
    }

    pub fn store(&self) -> &Arc<FeatureStore> {
        &self.store
    }

    fn skip(&self, id: MediaId) -> bool {
        self.store.has(id) || self.store.failed_recently(id, self.clock.now())
    }

    async fn extract(&self, job: Job) -> Committed {
        let slot = self.slots.acquire(Priority::Background).await;
        if (self.stat)(&job.path) != Some(job.stamp) {
            // Changed since it was hashed: its new ID comes as a hand-off.
            return Committed::Ok;
        }
        let result = self.extractor.extract(&job.path, job.kind).await;
        let unchanged = (self.stat)(&job.path) == Some(job.stamp);
        drop(slot);
        let store = Arc::clone(&self.store);
        match result {
            Ok(sig) if unchanged => {
                let (id, kind) = (job.id, job.kind);
                let _ = tokio::task::spawn_blocking(move || store.put(id, kind, sig)).await;
                Committed::Ok
            }
            Ok(_) => {
                tracing::debug!(path = %job.path.display(), "file changed while it was read; discarded");
                Committed::Ok
            }
            Err(ExtractError::Gone) => Committed::Ok,
            Err(ExtractError::Failed(why)) => {
                tracing::debug!(path = %job.path.display(), why, "no similarity features");
                let (id, at) = (job.id, self.clock.now());
                let _ = tokio::task::spawn_blocking(move || store.fail(id, at)).await;
                Committed::Failed
            }
            Err(ExtractError::NoTools(error)) => {
                Committed::Stop(format!("cannot run ffmpeg: {error}"))
            }
        }
    }
}

impl Pass for FeaturePass {
    type Job = Job;
    type Key = MediaId;
    type Done = Committed;

    const ID: TaskId = TASK_ID;
    const TRIGGERABLE: bool = true;
    const FAILED: (&'static str, &'static str, &'static str) =
        ("file", "files", "could not be decoded");

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Similarity features")
    }

    fn detail(&self) -> Option<String> {
        let sigs = self.store.len();
        let failed = self.store.failures(self.clock.now());
        Some(if failed > 0 {
            format!("{sigs} files done; {failed} failed in the last day")
        } else {
            format!("{sigs} files done")
        })
    }

    fn key(job: &Job) -> MediaId {
        job.id
    }

    /// New and changed files come through the content-ID hand-off; the
    /// catalogue's first batch and a rescan walk every ID without a
    /// signature.
    fn wanted(&self, file: File, why: Why) -> impl IntoIterator<Item = Job> {
        if why == Why::Changed {
            return None;
        }
        let kind = Kind::from_path(&file.path)?;
        let (stamp, id) = self.ids.get(&file.rel)?;
        (!self.skip(id)).then_some(Job {
            path: file.path,
            stamp,
            id,
            kind,
        })
    }

    fn run(self: Arc<Self>, job: Job) -> BoxFuture<'static, Committed> {
        Box::pin(async move {
            let id = job.id;
            if self.skip(id) || !self.running.lock().insert(id) {
                return Committed::Ok;
            }
            let done = self.extract(job).await;
            self.running.lock().remove(&id);
            done
        })
    }

    fn commit(&self, done: Committed) -> Committed {
        done
    }

    /// New signatures reach readers.
    fn flush(&self) -> Duration {
        self.store.publish();
        PUBLISH_EVERY
    }

    /// A rescan by hand tries failed files again too.
    fn rescanning(&self) {
        self.store.forget_failures();
    }
}

impl IdSink for Features {
    fn ready(&self, _rel: &str, path: &Path, stamp: Stamp, id: MediaId) {
        let Some(kind) = Kind::from_path(path) else {
            return;
        };
        self.push(Job {
            path: path.to_owned(),
            stamp,
            id,
            kind,
        });
    }
}

#[cfg(test)]
mod tests;
