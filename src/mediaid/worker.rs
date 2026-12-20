//! The hashing pass: the background task that keeps the [`IdStore`] in step
//! with the library.
//!
//! [`MediaIds`] follows the catalogue and owns one thread with a queue, like
//! the metadata pass. Change events go to the front; the full scan (the
//! catalogue's first batch) goes behind them. For every file it
//!
//! 1. stats it, and stops if the store already has an ID for that stamp, so a
//!    restart only hashes what is new or changed;
//! 2. takes the ID of a file that vanished lately with the same stamp (a
//!    rename or move), without reading anything;
//! 3. otherwise hashes the payload, and records the ID only if the file still
//!    has the stamp it had before the read.
//!
//! A `Gone` event is applied the moment it arrives, ahead of anything
//! queued, so the `Seen` of a renamed file finds its old ID.
//!
//! [`MediaIds::ensure`] hashes one file right away, on the caller's thread,
//! for someone who needs its ID now.

use parking_lot::Mutex;
use std::{
    borrow::Cow,
    collections::{HashSet, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    clock::Clock,
    index::{Follower, LibraryIndex, Source, Update},
    meta::{
        model::Stamp,
        worker::{FileStat, MetaChange},
    },
    tasks::{BackgroundTask, Outcome, TaskId, TaskStatus},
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
/// carried over from a moved file), and every file [`MediaIds::ensure`]
/// returns an ID for: what later passes keyed by content ID start from.
pub trait IdSink: Send + Sync {
    fn ready(&self, rel: &str, path: &Path, stamp: Stamp, id: MediaId);
}

enum Msg {
    Change(MetaChange),
    /// The catalogue's first batch: every file, as `(rel, path on disk)`.
    All(Vec<(String, PathBuf)>),
    #[cfg(test)]
    Idle(mpsc::Sender<()>),
}

struct Shared {
    status: Mutex<TaskStatus>,
    /// Bytes hashed since the pass last went idle, for the panel.
    bytes: AtomicU64,
}

impl Shared {
    fn set(&self, s: TaskStatus) {
        *self.status.lock() = s;
    }
}

pub struct MediaIds {
    tx: mpsc::Sender<Msg>,
    shared: Arc<Shared>,
    store: Arc<IdStore>,
    hasher: Arc<dyn Hasher>,
    sink: Option<Arc<dyn IdSink>>,
    /// Where catalogue paths are on disk.
    root: PathBuf,
}

impl std::fmt::Debug for MediaIds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaIds")
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

impl MediaIds {
    /// Starts the hashing thread for the library at `root`; the startup scan
    /// comes with the catalogue's first batch ([`Self::follow`]). The thread
    /// writes the store and stops once this is dropped.
    #[cfg(test)]
    pub fn start(
        store: Arc<IdStore>,
        hasher: Arc<dyn Hasher>,
        root: PathBuf,
        clock: Arc<dyn Clock>,
    ) -> io::Result<Self> {
        Self::start_with_sink(store, hasher, root, clock, None)
    }

    /// [`Self::start`], handing every new ID to `sink`.
    pub fn start_with_sink(
        store: Arc<IdStore>,
        hasher: Arc<dyn Hasher>,
        root: PathBuf,
        clock: Arc<dyn Clock>,
        sink: Option<Arc<dyn IdSink>>,
    ) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            status: Mutex::new(TaskStatus::Idle),
            bytes: AtomicU64::new(0),
        });
        let mut run = Run {
            store: Arc::clone(&store),
            hasher: Arc::clone(&hasher),
            clock,
            sink: sink.clone(),
            shared: Arc::clone(&shared),
            urgent: VecDeque::new(),
            queued: HashSet::new(),
            scan: VecDeque::new(),
            done: 0,
            busy: false,
            failed: 0,
            last_flush: Instant::now(),
            #[cfg(test)]
            idle_waiters: Vec::new(),
        };
        thread::Builder::new()
            .name("media-ids".into())
            .spawn(move || run.run(&rx))?;
        Ok(MediaIds {
            tx,
            shared,
            store,
            hasher,
            sink,
            root,
        })
    }

    /// Follows `index` from now on: its first batch is the startup scan.
    pub fn follow(self: &Arc<Self>, index: &LibraryIndex) -> io::Result<()> {
        index.follow("index-to-media-ids", self).map(drop)
    }
    pub fn store(&self) -> &Arc<IdStore> {
        &self.store
    }

    /// Queues one change, ahead of any scan in progress.
    pub fn notify(&self, change: MetaChange) {
        self.send(Msg::Change(change));
    }

    fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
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

    /// Writes the store if anything changed. Blocking.
    pub fn flush(&self) -> io::Result<Option<usize>> {
        self.store.flush()
    }

    /// Queues the startup scan of `files` (`(rel, path)`), as the
    /// catalogue's first batch does.
    #[cfg(test)]
    pub fn scan(&self, files: Vec<(String, PathBuf)>) {
        self.send(Msg::All(files));
    }

    /// Blocks until everything queued so far has been processed.
    #[cfg(test)]
    pub fn wait_idle(&self) {
        let (tx, rx) = mpsc::channel();
        self.send(Msg::Idle(tx));
        rx.recv().unwrap();
    }
}

impl Follower for MediaIds {
    fn apply(&self, source: Source, updates: Vec<Update>) {
        let path = |rel: &str| self.root.join(rel);
        match source {
            Source::Changes => {
                for u in updates {
                    match u {
                        Update::Seen(_, r) => self.notify(MetaChange::Seen {
                            rel: r.rel.to_string(),
                            path: path(&r.rel),
                        }),
                        Update::Gone(_, rel) => self.notify(MetaChange::Gone {
                            rel: rel.to_string(),
                        }),
                        Update::Touched(..) => {}
                    }
                }
            }
            Source::Startup => {
                let files = updates
                    .into_iter()
                    .filter_map(|u| match u {
                        Update::Seen(_, r) => Some((r.rel.to_string(), path(&r.rel))),
                        Update::Touched(..) | Update::Gone(..) => None,
                    })
                    .collect();
                self.send(Msg::All(files));
            }
            // Nothing to retry by hand: a file is hashed again when it changes.
            Source::Replay => {}
        }
    }
}

impl BackgroundTask for MediaIds {
    fn id(&self) -> TaskId {
        TASK_ID
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Content IDs")
    }

    fn status(&self) -> TaskStatus {
        self.shared.status.lock().clone()
    }

    fn detail(&self) -> Option<String> {
        let bytes = self.shared.bytes.load(Ordering::Relaxed);
        let files = self.store.len();
        Some(if bytes > 0 {
            format!("{files} files known; {} hashed this run", human(bytes))
        } else {
            format!("{files} files known")
        })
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

struct Run {
    store: Arc<IdStore>,
    hasher: Arc<dyn Hasher>,
    clock: Arc<dyn Clock>,
    sink: Option<Arc<dyn IdSink>>,
    shared: Arc<Shared>,
    urgent: VecDeque<(String, PathBuf)>,
    /// Paths waiting in `urgent`, so a burst of events hashes once.
    queued: HashSet<String>,
    scan: VecDeque<(String, PathBuf)>,
    done: u64,
    busy: bool,
    failed: u64,
    last_flush: Instant,
    #[cfg(test)]
    idle_waiters: Vec<mpsc::Sender<()>>,
}

impl Run {
    fn run(&mut self, rx: &mpsc::Receiver<Msg>) {
        loop {
            while let Ok(m) = rx.try_recv() {
                self.accept(m);
            }
            if self.step() {
                if self.last_flush.elapsed() >= FLUSH_EVERY {
                    self.flush();
                }
                continue;
            }
            self.went_idle();
            match rx.recv_timeout(FLUSH_EVERY) {
                Ok(m) => self.accept(m),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.flush();
                    return;
                }
            }
        }
    }

    fn accept(&mut self, m: Msg) {
        match m {
            Msg::Change(MetaChange::Seen { rel, path }) => {
                if self.queued.insert(rel.clone()) {
                    self.urgent.push_back((rel, path));
                }
            }
            Msg::Change(MetaChange::Gone { rel }) => {
                // A `Seen` still queued for it finds no file and does nothing.
                self.queued.remove(&rel);
                self.store.remove(&rel);
            }
            Msg::All(files) => self.plan(files),
            #[cfg(test)]
            Msg::Idle(tx) => self.idle_waiters.push(tx),
        }
    }

    /// Queues every file of the library; IDs of files not in it go.
    fn plan(&mut self, files: Vec<(String, PathBuf)>) {
        self.busy = true;
        let listed: HashSet<&str> = files.iter().map(|(rel, _)| rel.as_str()).collect();
        let dropped = self.store.retain(|rel| listed.contains(rel));
        if dropped > 0 {
            tracing::info!(
                files = dropped,
                "dropped media IDs of files no longer in the library"
            );
        }
        tracing::info!(files = files.len(), "media ID scan started");
        self.scan.extend(files);
    }

    fn step(&mut self) -> bool {
        let (rel, path) = if let Some(job) = self.urgent.pop_front() {
            self.queued.remove(&job.0);
            job
        } else if let Some(job) = self.scan.pop_front() {
            job
        } else {
            return false;
        };
        self.refresh(&rel, &path);
        self.busy = true;
        self.done += 1;
        let left = (self.urgent.len() + self.scan.len()) as u64;
        self.shared.set(TaskStatus::Running {
            done: self.done,
            total: self.done + left,
        });
        true
    }

    fn went_idle(&mut self) {
        if self.busy {
            self.busy = false;
            tracing::info!(
                files = self.done,
                failed = self.failed,
                "media IDs up to date"
            );
            let outcome = match self.failed {
                0 => Outcome::Ok,
                n => Outcome::Failed(format!("{n} files could not be read")),
            };
            self.shared.set(TaskStatus::Finished {
                at: self.clock.now(),
                outcome,
            });
            self.done = 0;
            self.failed = 0;
            self.shared.bytes.store(0, Ordering::Relaxed);
        }
        self.flush();
        #[cfg(test)]
        for tx in self.idle_waiters.drain(..) {
            let _ = tx.send(());
        }
    }

    fn flush(&mut self) {
        match self.store.flush() {
            Ok(Some(bytes)) => tracing::debug!(bytes, "media ID store written"),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "cannot write the media ID store"),
        }
        self.last_flush = Instant::now();
    }

    fn hand_off(&self, rel: &str, path: &Path, stamp: Stamp, id: MediaId) {
        if let Some(sink) = &self.sink {
            sink.ready(rel, path, stamp, id);
        }
    }

    fn refresh(&mut self, rel: &str, path: &Path) {
        let stamp = match self.hasher.stamp(path) {
            Ok(s) => s,
            // Its `Gone` event (or the next scan) drops the record.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(path = rel, %error, "cannot stat file for its media ID");
                self.failed += 1;
                return;
            }
        };
        if self.store.id_of(rel, Some(stamp)).is_some() {
            return;
        }
        if let Some(id) = self.store.adopt(stamp) {
            tracing::debug!(path = rel, "media ID carried over from a moved file");
            self.store.put(rel, stamp, id);
            self.hand_off(rel, path, stamp, id);
            return;
        }
        let id = match self.hasher.hash(path) {
            Ok(id) => id,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(path = rel, %error, "cannot hash file");
                self.failed += 1;
                return;
            }
        };
        self.shared.bytes.fetch_add(stamp.size, Ordering::Relaxed);
        if self.hasher.stamp(path).is_ok_and(|s| s == stamp) {
            self.store.put(rel, stamp, id);
            self.hand_off(rel, path, stamp, id);
        } else {
            // Its change event brings it back.
            tracing::debug!(path = rel, "file changed while it was hashed; discarded");
        }
    }
}
