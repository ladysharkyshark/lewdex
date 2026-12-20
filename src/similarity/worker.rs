//! The "Similarity features" pass: keeps the [`FeatureStore`] in step with the
//! library.
//!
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
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use tokio::{sync::mpsc, task::JoinSet};

use super::{
    extract::{ExtractError, Extractor},
    store::FeatureStore,
};
use crate::{
    clock::Clock,
    index::{Follower, LibraryIndex, Replay, Source, Update},
    library::Kind,
    mediaid::{MediaId, store::IdStore, worker::IdSink},
    meta::{model::Stamp, worker::FileStat},
    slots::{Priority, Slots},
    tasks::{AlreadyRunning, BackgroundTask, Outcome, TaskId, TaskStatus, Triggerable},
};

/// The pass's id in the status panel.
pub const TASK_ID: TaskId = TaskId("similarity");

/// How often new signatures are published while the pass is busy.
pub const PUBLISH_EVERY: Duration = Duration::from_secs(30);

/// One file to extract.
#[derive(Debug, Clone)]
struct Job {
    path: PathBuf,
    stamp: Stamp,
    id: MediaId,
    kind: Kind,
}

enum Msg {
    File(Job),
    /// Every file in the library, as `(rel, path on disk)`.
    Walk(Vec<(String, PathBuf)>),
    #[cfg(test)]
    Idle(tokio::sync::oneshot::Sender<()>),
}

/// How a file's stamp is read. The real one stats; tests can change files.
pub type StatFn = Arc<dyn Fn(&Path) -> Option<Stamp> + Send + Sync>;

pub fn stat_file() -> StatFn {
    Arc::new(|p| FileStat::of(p).ok().map(|s| s.stamp))
}

pub struct Features {
    tx: mpsc::UnboundedSender<Msg>,
    status: Arc<Mutex<TaskStatus>>,
    store: Arc<FeatureStore>,
    clock: Arc<dyn Clock>,
    /// Where catalogue paths are on disk.
    root: PathBuf,
    /// Asks the catalogue for every file again; set once it is followed.
    replay: OnceLock<Replay>,
}

impl std::fmt::Debug for Features {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Features")
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

/// What the pass needs from the rest of the app.
pub struct Setup {
    pub store: Arc<FeatureStore>,
    pub ids: Arc<IdStore>,
    /// The media root: where catalogue paths are on disk.
    pub root: PathBuf,
    pub extractor: Arc<dyn Extractor>,
    pub slots: Arc<Slots>,
    /// How many slots it may hold at once (at least 1).
    pub jobs: usize,
    pub clock: Arc<dyn Clock>,
    pub stat: StatFn,
}

impl Features {
    /// Starts the pass on the current tokio runtime; the startup walk comes
    /// with the catalogue's first batch ([`Self::follow`]). It stops
    /// (abandoning work in progress) once this is dropped.
    pub fn start(setup: Setup) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let status = Arc::new(Mutex::new(TaskStatus::Idle));
        let store = Arc::clone(&setup.store);
        let clock = Arc::clone(&setup.clock);
        let root = setup.root.clone();
        let run = Run {
            jobs: setup.jobs.max(1),
            setup,
            status: Arc::clone(&status),
            urgent: VecDeque::new(),
            walk: VecDeque::new(),
            queued: HashSet::new(),
            done: 0,
            failed: 0,
            busy: false,
            failure: None,
            last_publish: Instant::now(),
            #[cfg(test)]
            idle_waiters: Vec::new(),
        };
        tokio::spawn(run.run(rx));
        Features {
            tx,
            status,
            store,
            clock,
            root,
            replay: OnceLock::new(),
        }
    }

    /// Follows `index` from now on: its first batch is the startup walk.
    pub fn follow(self: &Arc<Self>, index: &LibraryIndex) -> std::io::Result<()> {
        let replay = index.follow("index-to-similarity", self)?;
        let _ = self.replay.set(replay);
        Ok(())
    }

    pub fn store(&self) -> &Arc<FeatureStore> {
        &self.store
    }

    /// Resolves once everything queued so far is done.
    #[cfg(test)]
    pub async fn wait_idle(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = self.tx.send(Msg::Idle(tx));
        let _ = rx.await;
    }
}

impl IdSink for Features {
    fn ready(&self, _rel: &str, path: &Path, stamp: Stamp, id: MediaId) {
        let Some(kind) = Kind::from_path(path) else {
            return;
        };
        let _ = self.tx.send(Msg::File(Job {
            path: path.to_owned(),
            stamp,
            id,
            kind,
        }));
    }
}

impl BackgroundTask for Features {
    fn id(&self) -> TaskId {
        TASK_ID
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Similarity features")
    }

    fn status(&self) -> TaskStatus {
        self.status.lock().clone()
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
}

impl Triggerable for Features {
    /// Tries every file without a signature again, failed ones included.
    fn trigger(&self) -> Result<(), AlreadyRunning> {
        self.rescan(|| self.replay.get().is_some_and(Replay::replay))
    }
}

impl Features {
    /// Starts a walk by hand, unless the pass is busy: `replay` asks for
    /// every file again and says whether it will come.
    fn rescan(&self, replay: impl FnOnce() -> bool) -> Result<(), AlreadyRunning> {
        if self.status().is_running() {
            return Err(AlreadyRunning);
        }
        self.store.forget_failures();
        if !replay() {
            tracing::error!("the similarity pass is not following the catalogue");
        }
        Ok(())
    }

    /// Queues a walk over `files` (`(rel, path)`), as the catalogue's first
    /// batch does.
    #[cfg(test)]
    pub fn walk(&self, files: Vec<(String, PathBuf)>) {
        let _ = self.tx.send(Msg::Walk(files));
    }

    /// What triggering from the status panel does, with the catalogue's
    /// replay played by `files`.
    #[cfg(test)]
    pub fn rescan_with(&self, files: Vec<(String, PathBuf)>) -> Result<(), AlreadyRunning> {
        self.rescan(|| {
            self.walk(files);
            true
        })
    }
}

impl Follower for Features {
    fn apply(&self, source: Source, updates: Vec<Update>) {
        // New and changed files come through the content-ID hand-off.
        if source == Source::Changes {
            return;
        }
        let files = updates
            .into_iter()
            .filter_map(|u| match u {
                Update::Seen(_, r) => Some((r.rel.to_string(), self.root.join(&*r.rel))),
                Update::Touched(..) | Update::Gone(..) => None,
            })
            .collect();
        let _ = self.tx.send(Msg::Walk(files));
    }
}

type Done = (Job, Result<mediasig::Signature, ExtractError>, bool);

struct Run {
    setup: Setup,
    jobs: usize,
    status: Arc<Mutex<TaskStatus>>,
    urgent: VecDeque<Job>,
    walk: VecDeque<Job>,
    /// IDs waiting in either queue or being extracted.
    queued: HashSet<MediaId>,
    done: u64,
    failed: u64,
    busy: bool,
    failure: Option<String>,
    last_publish: Instant,
    #[cfg(test)]
    idle_waiters: Vec<tokio::sync::oneshot::Sender<()>>,
}

impl Run {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Msg>) {
        let mut running: JoinSet<Done> = JoinSet::new();
        loop {
            while running.len() < self.jobs
                && let Some(job) = self.next_job()
            {
                running.spawn(extract(
                    job,
                    Arc::clone(&self.setup.extractor),
                    Arc::clone(&self.setup.slots),
                    Arc::clone(&self.setup.stat),
                ));
            }
            if running.is_empty() {
                self.went_idle();
                match rx.recv().await {
                    Some(m) => self.accept(m),
                    None => return,
                }
                continue;
            }
            tokio::select! {
                m = rx.recv() => match m {
                    Some(m) => self.accept(m),
                    None => return,
                },
                Some(done) = running.join_next() => {
                    if let Ok(done) = done {
                        self.finish(done).await;
                    }
                }
            }
        }
    }

    fn accept(&mut self, m: Msg) {
        match m {
            Msg::File(job) => {
                if self.queued.insert(job.id) {
                    self.urgent.push_back(job);
                }
            }
            Msg::Walk(files) => self.plan_walk(files),
            #[cfg(test)]
            Msg::Idle(tx) => self.idle_waiters.push(tx),
        }
    }

    /// Queues every library file whose ID has no signature yet.
    fn plan_walk(&mut self, files: Vec<(String, PathBuf)>) {
        self.busy = true;
        self.failure = None;
        let now = self.setup.clock.now();
        let store = &self.setup.store;
        let mut planned = 0_usize;
        for (rel, path) in files {
            let Some(kind) = Kind::from_path(&path) else {
                continue;
            };
            let Some((stamp, id)) = self.setup.ids.get(&rel) else {
                continue;
            };
            if store.has(id) || store.failed_recently(id, now) || !self.queued.insert(id) {
                continue;
            }
            self.walk.push_back(Job {
                path,
                stamp,
                id,
                kind,
            });
            planned += 1;
        }
        tracing::info!(files = planned, "similarity features: walk planned");
    }

    fn next_job(&mut self) -> Option<Job> {
        let now = self.setup.clock.now();
        loop {
            let job = self.urgent.pop_front().or_else(|| self.walk.pop_front())?;
            let store = &self.setup.store;
            if store.has(job.id) || store.failed_recently(job.id, now) {
                self.queued.remove(&job.id);
                continue;
            }
            self.busy = true;
            return Some(job);
        }
    }

    async fn finish(&mut self, (job, result, unchanged): Done) {
        self.queued.remove(&job.id);
        self.done += 1;
        let store = Arc::clone(&self.setup.store);
        match result {
            Ok(sig) if unchanged => {
                let (id, kind) = (job.id, job.kind);
                let _ = tokio::task::spawn_blocking(move || store.put(id, kind, sig)).await;
            }
            Ok(_) => {
                tracing::debug!(path = %job.path.display(), "file changed while it was read; discarded");
            }
            Err(ExtractError::Gone) => {}
            Err(ExtractError::Failed(why)) => {
                tracing::debug!(path = %job.path.display(), why, "no similarity features");
                self.failed += 1;
                let (id, at) = (job.id, self.setup.clock.now());
                let _ = tokio::task::spawn_blocking(move || store.fail(id, at)).await;
            }
            Err(ExtractError::NoTools(error)) => {
                tracing::warn!(%error, "cannot run ffmpeg; similarity features paused until triggered");
                self.failure = Some(format!("cannot run ffmpeg: {error}"));
                for job in self.urgent.drain(..).chain(self.walk.drain(..)) {
                    self.queued.remove(&job.id);
                }
            }
        }
        if self.last_publish.elapsed() >= PUBLISH_EVERY {
            self.publish();
        }
        // Waiting or in progress.
        let left = self.queued.len() as u64;
        self.set(TaskStatus::Running {
            done: self.done,
            total: self.done + left,
        });
    }

    fn publish(&mut self) {
        self.setup.store.publish();
        self.last_publish = Instant::now();
    }

    fn went_idle(&mut self) {
        if self.busy {
            self.busy = false;
            tracing::info!(
                files = self.done,
                failed = self.failed,
                "similarity features up to date"
            );
            let outcome = match (self.failure.take(), self.failed) {
                (Some(why), _) => Outcome::Failed(why),
                (None, 0) => Outcome::Ok,
                (None, n) => Outcome::Failed(format!("{n} files could not be decoded")),
            };
            self.set(TaskStatus::Finished {
                at: self.setup.clock.now(),
                outcome,
            });
            self.done = 0;
            self.failed = 0;
        }
        self.publish();
        #[cfg(test)]
        for tx in self.idle_waiters.drain(..) {
            let _ = tx.send(());
        }
    }

    fn set(&self, s: TaskStatus) {
        *self.status.lock() = s;
    }
}

/// Extracts one file under a background slot. The `bool` is whether the file
/// still had the job's stamp before and after.
async fn extract(job: Job, extractor: Arc<dyn Extractor>, slots: Arc<Slots>, stat: StatFn) -> Done {
    let _slot = slots.acquire(Priority::Background).await;
    if stat(&job.path) != Some(job.stamp) {
        return (job, Err(ExtractError::Gone), false);
    }
    let result = extractor.extract(&job.path, job.kind).await;
    let unchanged = stat(&job.path) == Some(job.stamp);
    (job, result, unchanged)
}

#[cfg(test)]
mod tests;
