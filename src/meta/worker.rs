//! The metadata pass: the only place media files are read for metadata.
//!
//! [`MetadataWorker`] owns a dedicated thread with a queue. Change events
//! ([`MetaChange`]) go to the front of the queue; a full scan (at startup, or
//! triggered from the status panel) goes behind them. For every file it
//!
//! 1. stats it, and stops there if the store already describes that version
//!    (same stamp), so a rescan of an unchanged library reads nothing;
//! 2. makes sure the file has a record, so date added (birth time, else
//!    mtime) is known even before its metadata is;
//! 3. reads it with the [`MetadataReader`] and records the snapshot, or the
//!    error as "unreadable";
//! 4. commits that only if the file is still the version it read, checked
//!    while holding the store's lock, so an edit that lands meanwhile is never
//!    overwritten by the stale read.
//!
//! A scan first gives every file it has never seen a pending record (a stat
//! each, no reads), so date added is available for sorting within moments of
//! startup, and then reads in a second sweep.
//!
//! The store is written every few seconds while busy and whenever the queue
//! runs dry.

use std::{
    borrow::Cow,
    collections::{HashSet, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use crate::tasks::{AlreadyRunning, BackgroundTask, Outcome, TaskId, TaskStatus, Triggerable};

use super::{
    MetaError,
    cache::{MetaCache, MetaState, Record},
    model::{Snapshot, Stamp},
};

/// The metadata scan's id in the status panel.
pub const TASK_ID: TaskId = TaskId("metadata");

/// How often the store is written while the worker is busy.
const FLUSH_EVERY: Duration = Duration::from_secs(5);
/// While busy, the store is written at most once per this many times the
/// last write took: a large store isn't rewritten every few seconds for the
/// whole of a first scan.
const FLUSH_COST_FACTOR: u32 = 20;
/// The longest gap between writes while busy.
const FLUSH_AT_MOST: Duration = Duration::from_secs(5 * 60);

/// Where metadata comes from. The real one is [`FsReader`]; tests use fakes.
pub trait MetadataReader: Send + Sync {
    fn read(&self, path: &Path) -> Result<Snapshot, MetaError>;

    /// The file's stamp and birth time.
    fn stat(&self, path: &Path) -> io::Result<FileStat> {
        FileStat::of(path)
    }

    /// Whether [`Self::read`] can do anything with this file.
    fn supports(&self, path: &Path) -> bool {
        super::is_implemented(path)
    }
}

/// Reads files with the format backends.
#[derive(Clone, Copy, Debug, Default)]
pub struct FsReader;

impl MetadataReader for FsReader {
    fn read(&self, path: &Path) -> Result<Snapshot, MetaError> {
        super::read_snapshot(path)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStat {
    pub stamp: Stamp,
    /// Birth time where the filesystem has one, else mtime.
    pub born: Option<SystemTime>,
}

impl FileStat {
    pub fn of(path: &Path) -> io::Result<FileStat> {
        let meta = fs::metadata(path)?;
        let stamp = Stamp::of(&meta).ok_or_else(|| io::Error::other("file has no usable mtime"))?;
        Ok(FileStat {
            stamp,
            born: meta.created().or_else(|_| meta.modified()).ok(),
        })
    }
}

/// What changed in the library. The catalogue's change feed maps its
/// `Added`/`Changed`/`Removed` events onto these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetaChange {
    /// The file exists (new, or possibly changed): bring its record up to date.
    Seen { rel: String, path: PathBuf },
    /// The file is gone: drop its record.
    Gone { rel: String },
}

/// Every file the library holds, as `(rel, path on disk)`; what a full scan
/// walks. An empty list is taken to mean "media drive not mounted", and then
/// no record is dropped.
pub type FileList = Arc<dyn Fn() -> Vec<(String, PathBuf)> + Send + Sync>;

enum Msg {
    Change(MetaChange),
    Scan {
        /// Hand-triggered: also retry files that were unreadable.
        manual: bool,
    },
    /// Answered once everything sent before it has been processed.
    #[cfg(test)]
    Idle(mpsc::Sender<()>),
}

struct Shared {
    status: Mutex<TaskStatus>,
    /// A full scan is queued or running.
    scanning: AtomicBool,
}

impl Shared {
    fn set(&self, s: TaskStatus) {
        *self.status.lock().unwrap_or_else(|e| e.into_inner()) = s;
    }
}

pub struct MetadataWorker {
    tx: mpsc::Sender<Msg>,
    shared: Arc<Shared>,
    cache: Arc<MetaCache>,
}

impl std::fmt::Debug for MetadataWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetadataWorker")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl MetadataWorker {
    /// Starts the worker thread and queues the startup scan. The thread
    /// writes the store out and stops once the worker is dropped.
    pub fn start(
        cache: Arc<MetaCache>,
        reader: Arc<dyn MetadataReader>,
        files: FileList,
    ) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            status: Mutex::new(TaskStatus::Idle),
            scanning: AtomicBool::new(false),
        });
        let mut run = Run {
            cache: Arc::clone(&cache),
            reader,
            files,
            shared: Arc::clone(&shared),
            urgent: VecDeque::new(),
            queued: HashSet::new(),
            scan: VecDeque::new(),
            done: 0,
            busy: false,
            unreadable: 0,
            failure: None,
            last_flush: Instant::now(),
            flush_every: FLUSH_EVERY,
            #[cfg(test)]
            idle_waiters: Vec::new(),
        };
        thread::Builder::new()
            .name("metadata".into())
            .spawn(move || run.run(&rx))?;
        let worker = Self { tx, shared, cache };
        let _ = worker.start_scan(false);
        Ok(worker)
    }

    pub fn cache(&self) -> &Arc<MetaCache> {
        &self.cache
    }

    /// Queues one change, ahead of any scan in progress.
    pub fn notify(&self, change: MetaChange) {
        let _ = self.tx.send(Msg::Change(change));
    }

    /// Brings the store in line with a listing of the library, sending only
    /// what differs: files whose record is missing, pending or for another
    /// stamp, and records of files no longer listed. Memory only; cheap
    /// enough to run every few seconds.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "superseded by the catalogue's change feed (Library::follow_metadata)"
        )
    )]
    pub fn sync_with(&self, files: &[(String, PathBuf, Option<Stamp>)]) {
        if files.is_empty() {
            return;
        }
        let mut listed = HashSet::with_capacity(files.len());
        for (rel, path, stamp) in files {
            listed.insert(rel.as_str());
            let stale = match self.cache.get(rel) {
                None => true,
                Some(r) => {
                    matches!(r.state, MetaState::Pending) || (stamp.is_some() && r.stamp != *stamp)
                }
            };
            if stale {
                self.notify(MetaChange::Seen {
                    rel: rel.clone(),
                    path: path.clone(),
                });
            }
        }
        for rel in self.cache.rels() {
            if !listed.contains(rel.as_str()) {
                self.notify(MetaChange::Gone { rel });
            }
        }
    }

    fn start_scan(&self, manual: bool) -> Result<(), AlreadyRunning> {
        if self.shared.scanning.swap(true, Ordering::AcqRel) {
            return Err(AlreadyRunning);
        }
        self.shared.set(TaskStatus::Running { done: 0, total: 0 });
        if self.tx.send(Msg::Scan { manual }).is_err() {
            // Only after the thread died (a panic); nothing will run it.
            tracing::error!("metadata worker is not running");
            self.shared.scanning.store(false, Ordering::Release);
        }
        Ok(())
    }

    /// Blocks until everything queued so far has been processed.
    #[cfg(test)]
    pub fn wait_idle(&self) {
        let (tx, rx) = mpsc::channel();
        self.tx.send(Msg::Idle(tx)).unwrap();
        rx.recv().unwrap();
    }
}

impl BackgroundTask for MetadataWorker {
    fn id(&self) -> TaskId {
        TASK_ID
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Metadata scan")
    }

    fn status(&self) -> TaskStatus {
        self.shared
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Triggerable for MetadataWorker {
    /// Rescans the whole library, retrying files that were unreadable.
    fn trigger(&self) -> Result<(), AlreadyRunning> {
        self.start_scan(true)
    }
}

enum Job {
    /// Make sure the file has a record (date added); no reading.
    Seed { rel: String, path: PathBuf },
    /// Bring the record up to date.
    Read {
        rel: String,
        path: PathBuf,
        retry_unreadable: bool,
    },
}

struct Run {
    cache: Arc<MetaCache>,
    reader: Arc<dyn MetadataReader>,
    files: FileList,
    shared: Arc<Shared>,
    /// Change events, served first.
    urgent: VecDeque<MetaChange>,
    /// `Seen` paths waiting in `urgent`, so a burst of events reads once.
    queued: HashSet<String>,
    scan: VecDeque<Job>,
    /// Jobs finished since the worker last went idle.
    done: u64,
    busy: bool,
    unreadable: u64,
    /// Why the current scan could not run, if it couldn't.
    failure: Option<String>,
    last_flush: Instant,
    /// Gap between writes while busy; see [`FLUSH_COST_FACTOR`].
    flush_every: Duration,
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
                if self.last_flush.elapsed() >= self.flush_every {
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
            Msg::Change(c) => {
                match &c {
                    MetaChange::Seen { rel, .. } => {
                        if !self.queued.insert(rel.clone()) {
                            return;
                        }
                    }
                    // A later `Seen` must be queued again, behind this.
                    MetaChange::Gone { rel } => {
                        self.queued.remove(rel);
                    }
                }
                self.urgent.push_back(c);
            }
            Msg::Scan { manual } => self.plan_scan(manual),
            #[cfg(test)]
            Msg::Idle(tx) => self.idle_waiters.push(tx),
        }
    }

    fn plan_scan(&mut self, manual: bool) {
        self.shared.scanning.store(true, Ordering::Release);
        self.busy = true;
        let files = (self.files)();
        if files.is_empty() {
            tracing::info!("library is empty (media drive not mounted?); metadata scan skipped");
            self.failure = Some("the library is empty; is the media drive mounted?".into());
            return;
        }
        let listed: HashSet<&str> = files.iter().map(|(rel, _)| rel.as_str()).collect();
        let dropped = self.cache.retain(|rel| listed.contains(rel));
        if dropped > 0 {
            tracing::info!(
                records = dropped,
                "dropped metadata of files no longer in the library"
            );
        }
        // Unknown files first, stat only, so every file has a date added
        // before the slow part starts.
        for (rel, path) in &files {
            if self.cache.get(rel).is_none() {
                self.scan.push_back(Job::Seed {
                    rel: rel.clone(),
                    path: path.clone(),
                });
            }
        }
        for (rel, path) in files {
            self.scan.push_back(Job::Read {
                rel,
                path,
                retry_unreadable: manual,
            });
        }
        tracing::info!(
            files = listed_len(&self.scan),
            manual,
            "metadata scan started"
        );
    }

    /// Does one unit of work; false when there is none.
    fn step(&mut self) -> bool {
        if let Some(c) = self.urgent.pop_front() {
            match c {
                MetaChange::Seen { rel, path } => {
                    self.queued.remove(&rel);
                    self.refresh(&rel, &path, false);
                }
                MetaChange::Gone { rel } => self.cache.remove(&rel),
            }
        } else if let Some(job) = self.scan.pop_front() {
            match job {
                Job::Seed { rel, path } => self.seed(&rel, &path),
                Job::Read {
                    rel,
                    path,
                    retry_unreadable,
                } => self.refresh(&rel, &path, retry_unreadable),
            }
        } else {
            return false;
        }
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
            if self.shared.scanning.swap(false, Ordering::AcqRel) {
                tracing::info!(
                    files = self.done,
                    unreadable = self.unreadable,
                    "metadata scan finished"
                );
            }
            self.shared.set(TaskStatus::Finished {
                at: self.cache.clock().now(),
                outcome: self.failure.take().map_or(Outcome::Ok, Outcome::Failed),
            });
            self.done = 0;
            self.unreadable = 0;
        }
        self.flush();
        #[cfg(test)]
        for tx in self.idle_waiters.drain(..) {
            let _ = tx.send(());
        }
    }

    fn flush(&mut self) {
        let started = Instant::now();
        match self.cache.flush() {
            Ok(Some(bytes)) => {
                let took = started.elapsed();
                self.flush_every = took
                    .saturating_mul(FLUSH_COST_FACTOR)
                    .clamp(FLUSH_EVERY, FLUSH_AT_MOST);
                tracing::debug!(
                    bytes,
                    elapsed_ms = took.as_millis(),
                    next_s = self.flush_every.as_secs(),
                    "metadata store written"
                );
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "cannot write the metadata store"),
        }
        self.last_flush = Instant::now();
    }

    fn added(&self, old: Option<&Record>, stat: &FileStat) -> SystemTime {
        old.map(|r| r.added)
            .or(stat.born)
            .unwrap_or_else(|| self.cache.clock().now())
    }

    fn seed(&self, rel: &str, path: &Path) {
        let Ok(stat) = self.reader.stat(path) else {
            return;
        };
        self.cache.update(rel, |old| {
            old.cloned().unwrap_or_else(|| Record {
                stamp: None,
                added: self.added(None, &stat),
                state: MetaState::Pending,
            })
        });
    }

    fn refresh(&mut self, rel: &str, path: &Path, retry_unreadable: bool) {
        let stat = match self.reader.stat(path) {
            Ok(s) => s,
            // Its `Gone` event (or the next scan) drops the record.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(path = rel, %error, "cannot stat file for metadata");
                return;
            }
        };
        let old = self.cache.get(rel);
        if let Some(r) = &old
            && r.stamp == Some(stat.stamp)
        {
            match r.state {
                MetaState::Ready(_) | MetaState::Unsupported => return,
                MetaState::Unreadable(_) if !retry_unreadable => return,
                MetaState::Unreadable(_) | MetaState::Pending => {}
            }
        }
        let added = self.added(old.as_ref(), &stat);
        if !self.reader.supports(path) {
            self.cache.update(rel, |old| Record {
                stamp: Some(stat.stamp),
                added: old.map_or(added, |r| r.added),
                state: MetaState::Unsupported,
            });
            return;
        }
        if old.is_none() {
            self.cache.update(rel, |old| {
                old.cloned().unwrap_or(Record {
                    stamp: None,
                    added,
                    state: MetaState::Pending,
                })
            });
        }
        // The record as the read starts: an edit made meanwhile replaces it.
        let before = self.cache.get(rel);
        let state = match self.reader.read(path) {
            Ok(s) => MetaState::Ready(Arc::new(s)),
            Err(MetaError::NotFound) => return,
            Err(error) => {
                // Recorded with the file's stamp, so each version is
                // reported once.
                tracing::info!(path = rel, %error, "metadata unreadable");
                self.unreadable += 1;
                let why = match error {
                    MetaError::Parse(why) => why,
                    other => other.to_string(),
                };
                MetaState::Unreadable(why.into())
            }
        };
        // Stat outside the store's lock (handlers read it on the async
        // workers, and a stat can be slow on a sleeping disk); under the
        // lock, only check that no edit replaced the record meanwhile.
        let unchanged = self.reader.stat(path).is_ok_and(|s| s.stamp == stat.stamp);
        let applied = unchanged
            && self.cache.update_if(
                rel,
                |current| current == before.as_ref(),
                |old| Record {
                    stamp: Some(stat.stamp),
                    added: old.map_or(added, |r| r.added),
                    state,
                },
            );
        if !applied {
            // Its change event brings it back.
            tracing::debug!(
                path = rel,
                "file changed while its metadata was read; discarded"
            );
        }
    }
}

fn listed_len(scan: &VecDeque<Job>) -> usize {
    scan.iter()
        .filter(|j| matches!(j, Job::Read { .. }))
        .count()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::{clock::Clock, meta::model::Metadata};

    /// A clock tests move by hand.
    struct FakeClock(Mutex<SystemTime>);
    impl Clock for FakeClock {
        fn now(&self) -> SystemTime {
            *self.0.lock().unwrap()
        }
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[derive(Clone)]
    struct FakeFile {
        stamp: Stamp,
        born: Option<SystemTime>,
        title: Result<String, String>,
    }

    /// An in-memory "filesystem": paths are the relative paths.
    #[derive(Default)]
    struct FakeReader {
        files: Mutex<HashMap<PathBuf, FakeFile>>,
        reads: Mutex<Vec<PathBuf>>,
        /// Run in the middle of the next read (to simulate an edit racing it).
        during_read: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl FakeReader {
        fn put(&self, rel: &str, mtime: i64, born: Option<u64>, title: Result<&str, &str>) {
            self.files.lock().unwrap().insert(
                PathBuf::from(rel),
                FakeFile {
                    stamp: Stamp {
                        mtime_ns: mtime,
                        size: 1,
                    },
                    born: born.map(at),
                    title: title.map(str::to_owned).map_err(str::to_owned),
                },
            );
        }
        fn delete(&self, rel: &str) {
            self.files.lock().unwrap().remove(Path::new(rel));
        }
        fn reads(&self) -> Vec<String> {
            self.reads
                .lock()
                .unwrap()
                .drain(..)
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        }
    }

    impl MetadataReader for FakeReader {
        fn read(&self, path: &Path) -> Result<Snapshot, MetaError> {
            self.reads.lock().unwrap().push(path.to_owned());
            let hook = self.during_read.lock().unwrap().take();
            if let Some(h) = hook {
                h();
            }
            let f = self
                .files
                .lock()
                .unwrap()
                .get(path)
                .cloned()
                .ok_or(MetaError::NotFound)?;
            match f.title {
                Ok(t) => Ok(Snapshot {
                    metadata: Metadata {
                        title: Some(t),
                        ..Metadata::default()
                    },
                    ..Snapshot::default()
                }),
                Err(e) => Err(MetaError::Parse(e)),
            }
        }
        fn stat(&self, path: &Path) -> io::Result<FileStat> {
            let files = self.files.lock().unwrap();
            let f = files.get(path).ok_or(io::ErrorKind::NotFound)?;
            Ok(FileStat {
                stamp: f.stamp,
                born: f.born,
            })
        }
        fn supports(&self, path: &Path) -> bool {
            path.extension().is_some_and(|e| e == "mp4")
        }
    }

    struct Rig {
        _dir: tempfile::TempDir,
        clock: Arc<FakeClock>,
        reader: Arc<FakeReader>,
        worker: MetadataWorker,
    }

    impl Rig {
        fn new(setup: impl FnOnce(&FakeReader)) -> Rig {
            let dir = tempfile::tempdir().unwrap();
            Self::in_dir(dir, setup)
        }

        fn in_dir(dir: tempfile::TempDir, setup: impl FnOnce(&FakeReader)) -> Rig {
            let clock = Arc::new(FakeClock(Mutex::new(at(1_000))));
            let reader = Arc::new(FakeReader::default());
            setup(&reader);
            let cache = Arc::new(
                MetaCache::open(dir.path().join("meta.json"), {
                    let c: Arc<dyn Clock> = Arc::<FakeClock>::clone(&clock);
                    c
                })
                .unwrap(),
            );
            let listing = Arc::clone(&reader);
            let files: FileList = Arc::new(move || {
                let mut v: Vec<(String, PathBuf)> = listing
                    .files
                    .lock()
                    .unwrap()
                    .keys()
                    .map(|p| (p.to_string_lossy().into_owned(), p.clone()))
                    .collect();
                v.sort();
                v
            });
            let worker = MetadataWorker::start(
                cache,
                {
                    let r: Arc<dyn MetadataReader> = Arc::<FakeReader>::clone(&reader);
                    r
                },
                files,
            )
            .unwrap();
            Rig {
                _dir: dir,
                clock,
                reader,
                worker,
            }
        }

        fn record(&self, rel: &str) -> Option<Record> {
            self.worker.cache().get(rel)
        }

        fn title(&self, rel: &str) -> Option<String> {
            match self.record(rel)?.state {
                MetaState::Ready(s) => s.metadata.title.clone(),
                _ => None,
            }
        }

        fn seen(&self, rel: &str) {
            self.worker.notify(MetaChange::Seen {
                rel: rel.into(),
                path: rel.into(),
            });
        }
    }

    #[test]
    fn startup_scan_reads_every_supported_file_once() {
        let rig = Rig::new(|r| {
            r.put("pro/S/a.mp4", 1, Some(10), Ok("A"));
            r.put("pro/S/b.mp4", 1, None, Ok("B"));
            r.put("pro/S/c.webm", 1, Some(30), Ok("never read"));
        });
        rig.worker.wait_idle();
        assert_eq!(rig.title("pro/S/a.mp4").as_deref(), Some("A"));
        assert_eq!(rig.title("pro/S/b.mp4").as_deref(), Some("B"));
        let webm = rig.record("pro/S/c.webm").unwrap();
        assert_eq!(webm.state, MetaState::Unsupported);
        assert_eq!(
            webm.added,
            at(30),
            "unsupported files still get a date added"
        );
        // Birth time if there is one, otherwise the clock.
        assert_eq!(rig.record("pro/S/a.mp4").unwrap().added, at(10));
        assert_eq!(rig.record("pro/S/b.mp4").unwrap().added, at(1_000));
        let mut reads = rig.reader.reads();
        reads.sort();
        assert_eq!(reads, ["pro/S/a.mp4", "pro/S/b.mp4"]);
        assert!(matches!(
            rig.worker.status(),
            TaskStatus::Finished {
                outcome: Outcome::Ok,
                ..
            }
        ));

        // Nothing changed: a rescan reads nothing.
        rig.worker.trigger().unwrap();
        rig.worker.wait_idle();
        assert!(rig.reader.reads().is_empty());
    }

    #[test]
    fn pending_then_ready_then_edited_then_removed() {
        let rig = Rig::new(|_| {});
        rig.worker.wait_idle();
        assert!(rig.record("pro/new.mp4").is_none());

        // A new file arrives: pending until read, then ready.
        rig.reader.put("pro/new.mp4", 1, Some(50), Ok("first"));
        rig.seen("pro/new.mp4");
        rig.worker.wait_idle();
        assert_eq!(rig.title("pro/new.mp4").as_deref(), Some("first"));
        let added = rig.record("pro/new.mp4").unwrap().added;
        assert_eq!(added, at(50));

        // Edited through the app: the editor's put carries date added over.
        rig.reader.reads();
        let stamp = Stamp {
            mtime_ns: 2,
            size: 1,
        };
        rig.reader.put("pro/new.mp4", 2, Some(99), Ok("edited"));
        rig.worker.cache().put(
            "pro/new.mp4",
            stamp,
            Arc::new(Snapshot {
                metadata: Metadata {
                    title: Some("edited".into()),
                    ..Metadata::default()
                },
                ..Snapshot::default()
            }),
        );
        rig.seen("pro/new.mp4"); // the change feed reports it too
        rig.worker.wait_idle();
        assert!(
            rig.reader.reads().is_empty(),
            "the edit's snapshot is not read again"
        );
        let r = rig.record("pro/new.mp4").unwrap();
        assert_eq!((r.added, r.stamp), (added, Some(stamp)));
        assert_eq!(rig.title("pro/new.mp4").as_deref(), Some("edited"));

        // Changed outside the app: read again, date added kept.
        rig.reader.reads();
        rig.reader.put("pro/new.mp4", 3, Some(99), Ok("outside"));
        rig.seen("pro/new.mp4");
        rig.worker.wait_idle();
        assert_eq!(rig.reader.reads(), ["pro/new.mp4"]);
        assert_eq!(rig.title("pro/new.mp4").as_deref(), Some("outside"));
        assert_eq!(rig.record("pro/new.mp4").unwrap().added, added);

        // Removed.
        rig.reader.delete("pro/new.mp4");
        rig.worker.notify(MetaChange::Gone {
            rel: "pro/new.mp4".into(),
        });
        rig.worker.wait_idle();
        assert!(rig.record("pro/new.mp4").is_none());
    }

    #[test]
    fn unreadable_files_are_recorded_and_retried_by_hand() {
        let rig = Rig::new(|r| r.put("pro/bad.mp4", 1, Some(1), Err("truncated")));
        rig.worker.wait_idle();
        let r = rig.record("pro/bad.mp4").unwrap();
        assert!(matches!(&r.state, MetaState::Unreadable(e) if e.contains("truncated")));
        rig.reader.reads();

        // A change event for the same version doesn't retry it.
        rig.seen("pro/bad.mp4");
        rig.worker.wait_idle();
        assert!(rig.reader.reads().is_empty());

        // A triggered scan does.
        rig.reader
            .put("pro/bad.mp4", 1, Some(1), Ok("fixed reader"));
        rig.worker.trigger().unwrap();
        rig.worker.wait_idle();
        assert_eq!(rig.title("pro/bad.mp4").as_deref(), Some("fixed reader"));
    }

    #[test]
    fn an_edit_during_a_read_wins_over_the_stale_read() {
        let rig = Rig::new(|_| {});
        rig.worker.wait_idle();
        rig.reader.put("pro/a.mp4", 1, Some(1), Ok("old"));
        let (reader, cache) = (Arc::clone(&rig.reader), Arc::clone(rig.worker.cache()));
        *rig.reader.during_read.lock().unwrap() = Some(Box::new(move || {
            // The editor renames the new file in and records it.
            reader.put("pro/a.mp4", 2, Some(1), Ok("edited"));
            cache.put(
                "pro/a.mp4",
                Stamp {
                    mtime_ns: 2,
                    size: 1,
                },
                Arc::new(Snapshot {
                    metadata: Metadata {
                        title: Some("edited".into()),
                        ..Metadata::default()
                    },
                    ..Snapshot::default()
                }),
            );
        }));
        rig.seen("pro/a.mp4");
        rig.worker.wait_idle();
        assert_eq!(rig.title("pro/a.mp4").as_deref(), Some("edited"));
    }

    #[test]
    fn a_scan_drops_records_of_files_that_are_gone_unless_the_library_is_empty() {
        let rig = Rig::new(|r| {
            r.put("pro/a.mp4", 1, Some(1), Ok("A"));
            r.put("pro/b.mp4", 1, Some(1), Ok("B"));
        });
        rig.worker.wait_idle();
        rig.reader.delete("pro/a.mp4");
        rig.worker.trigger().unwrap();
        rig.worker.wait_idle();
        assert!(rig.record("pro/a.mp4").is_none());
        assert!(rig.record("pro/b.mp4").is_some());

        rig.reader.delete("pro/b.mp4");
        rig.worker.trigger().unwrap();
        rig.worker.wait_idle();
        assert!(
            rig.record("pro/b.mp4").is_some(),
            "unmounted drive: keep everything"
        );
    }

    #[test]
    fn trigger_while_scanning_is_already_running() {
        let rig = Rig::new(|r| r.put("pro/a.mp4", 1, Some(1), Ok("A")));
        // The startup scan is still queued or running.
        let second = rig.worker.trigger();
        rig.worker.wait_idle();
        // Either it was refused, or the first scan had already finished.
        if second.is_err() {
            assert_eq!(second, Err(AlreadyRunning));
        }
        assert!(rig.worker.trigger().is_ok());
        rig.worker.wait_idle();
        let TaskStatus::Finished { at: when, .. } = rig.worker.status() else {
            panic!("not finished: {:?}", rig.worker.status());
        };
        assert_eq!(when, at(1_000));
        *rig.clock.0.lock().unwrap() = at(2_000);
        rig.worker.trigger().unwrap();
        rig.worker.wait_idle();
        assert!(
            matches!(rig.worker.status(), TaskStatus::Finished { at: t, .. } if t == at(2_000))
        );
        assert_eq!(rig.worker.id(), TaskId("metadata"));
    }

    #[test]
    fn sync_with_sends_only_differences() {
        let rig = Rig::new(|r| {
            r.put("pro/a.mp4", 1, Some(1), Ok("A"));
            r.put("pro/b.mp4", 1, Some(1), Ok("B"));
        });
        rig.worker.wait_idle();
        rig.reader.reads();
        let st = |n| {
            Some(Stamp {
                mtime_ns: n,
                size: 1,
            })
        };
        rig.reader.put("pro/b.mp4", 2, Some(1), Ok("B2"));
        rig.reader.put("pro/c.mp4", 1, Some(1), Ok("C"));
        rig.reader.delete("pro/a.mp4");
        rig.worker.sync_with(&[
            ("pro/b.mp4".into(), "pro/b.mp4".into(), st(2)),
            ("pro/c.mp4".into(), "pro/c.mp4".into(), st(1)),
        ]);
        rig.worker.wait_idle();
        let mut reads = rig.reader.reads();
        reads.sort();
        assert_eq!(reads, ["pro/b.mp4", "pro/c.mp4"]);
        assert!(rig.record("pro/a.mp4").is_none());
        assert_eq!(rig.title("pro/b.mp4").as_deref(), Some("B2"));

        // Up to date: nothing is sent, nothing read.
        rig.worker.sync_with(&[
            ("pro/b.mp4".into(), "pro/b.mp4".into(), st(2)),
            ("pro/c.mp4".into(), "pro/c.mp4".into(), st(1)),
        ]);
        rig.worker.wait_idle();
        assert!(rig.reader.reads().is_empty());
    }

    #[test]
    fn the_store_survives_a_restart_and_nothing_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_owned();
        let setup = |r: &FakeReader| {
            r.put("pro/a.mp4", 1, Some(7), Ok("A"));
            r.put("pro/b.mp4", 1, Some(8), Err("broken"));
        };
        let rig = Rig::in_dir(dir, setup);
        rig.worker.wait_idle();
        let Rig {
            _dir: dir, worker, ..
        } = rig;
        drop(worker); // flushes on the way out
        assert!(path.join("meta.json").is_file());
        // Give the thread a moment to finish its final flush.
        for _ in 0..100 {
            if std::fs::read_to_string(path.join("meta.json")).is_ok_and(|s| s.contains("broken")) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let rig = Rig::in_dir(dir, setup);
        assert_eq!(
            rig.record("pro/a.mp4").unwrap().added,
            at(7),
            "known before the scan"
        );
        rig.worker.wait_idle();
        assert!(rig.reader.reads().is_empty());
        assert_eq!(rig.title("pro/a.mp4").as_deref(), Some("A"));
    }
}
