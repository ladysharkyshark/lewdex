//! The metadata pass: the only place media files are read for metadata.
//!
//! [`MetaPass`] runs on the [`pass`](crate::pass) engine ([`MetadataWorker`]),
//! which follows the catalogue: changes and files someone is looking at go
//! first, the full scan (the catalogue's first batch at startup, or a replay
//! of it triggered from the status panel) behind them. For every file it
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
//! The store is written whenever the queue runs dry, and while busy at a
//! gap that grows with how long the last write took.

use parking_lot::Mutex;
use std::{
    borrow::Cow,
    collections::HashSet,
    fs, io,
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use futures_util::future::BoxFuture;

use crate::{
    pass::{Committed, Engine, File, Pass, Why},
    tasks::TaskId,
};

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
        super::format_for(path).is_some()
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

/// The metadata pass, running.
pub type MetadataWorker = Engine<MetaPass>;

/// One file to bring up to date.
pub struct Job {
    rel: String,
    path: std::path::PathBuf,
    /// A rescan by hand: also retry a file that was unreadable.
    retry_unreadable: bool,
}

/// Reads metadata into the [`MetaCache`].
pub struct MetaPass {
    cache: Arc<MetaCache>,
    reader: Arc<dyn MetadataReader>,
    /// Gap between writes while busy; see [`FLUSH_COST_FACTOR`].
    flush_every: Mutex<Duration>,
}

impl MetaPass {
    pub fn new(cache: Arc<MetaCache>, reader: Arc<dyn MetadataReader>) -> Self {
        Self {
            cache,
            reader,
            flush_every: Mutex::new(FLUSH_EVERY),
        }
    }

    pub fn cache(&self) -> &Arc<MetaCache> {
        &self.cache
    }

    fn added(&self, old: Option<&Record>, stat: &FileStat) -> SystemTime {
        old.map(|r| r.added)
            .or(stat.born)
            .unwrap_or_else(|| self.cache.clock().now())
    }

    /// Gives a file the store has never seen a pending record (a stat, no
    /// read), so its date added is known before the slow part.
    fn seed(&self, rel: &str, path: &Path) {
        if self.cache.get(rel).is_some() {
            return;
        }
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

    /// Brings `rel`'s record up to date; true if the file is unreadable.
    fn refresh(&self, rel: &str, path: &Path, retry_unreadable: bool) -> bool {
        let stat = match self.reader.stat(path) {
            Ok(s) => s,
            // Its `Gone` (or the next startup) drops the record.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return false,
            Err(error) => {
                tracing::warn!(path = rel, %error, "cannot stat file for metadata");
                return false;
            }
        };
        let old = self.cache.get(rel);
        if let Some(r) = &old
            && r.stamp == Some(stat.stamp)
        {
            match r.state {
                MetaState::Ready(_) | MetaState::Unsupported => return false,
                MetaState::Unreadable(_) if !retry_unreadable => return false,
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
            return false;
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
        let (state, unreadable) = match self.reader.read(path) {
            Ok(s) => (MetaState::Ready(Arc::new(s)), false),
            Err(MetaError::NotFound) => return false,
            Err(error) => {
                // Recorded with the file's stamp, so each version is
                // reported once.
                tracing::info!(path = rel, %error, "metadata unreadable");
                let why = match error {
                    MetaError::Parse(why) => why,
                    other => other.to_string(),
                };
                (MetaState::Unreadable(why.into()), true)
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
        applied && unreadable
    }
}

impl Pass for MetaPass {
    type Job = Job;
    type Key = String;
    /// Whether the file was unreadable.
    type Done = bool;

    const ID: TaskId = TASK_ID;
    const TRIGGERABLE: bool = true;
    const FAILED: (&'static str, &'static str, &'static str) =
        ("file", "files", "could not be read");

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Metadata scan")
    }

    fn key(job: &Job) -> String {
        job.rel.clone()
    }

    fn wanted(&self, file: File, why: Why) -> impl IntoIterator<Item = Job> {
        if why != Why::Changed {
            self.seed(&file.rel, &file.path);
        }
        Some(Job {
            rel: file.rel,
            path: file.path,
            retry_unreadable: why == Why::Rescan,
        })
    }

    fn run(self: Arc<Self>, job: Job) -> BoxFuture<'static, bool> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                self.refresh(&job.rel, &job.path, job.retry_unreadable)
            })
            .await
            .unwrap_or(false)
        })
    }

    fn commit(&self, unreadable: bool) -> Committed {
        if unreadable {
            Committed::Failed
        } else {
            Committed::Ok
        }
    }

    fn gone(&self, rel: &str) {
        self.cache.remove(rel);
    }

    fn prune(&self, keep: &HashSet<&str>) {
        let dropped = self.cache.retain(|rel| keep.contains(rel));
        if dropped > 0 {
            tracing::info!(
                records = dropped,
                "dropped metadata of files no longer in the library"
            );
        }
    }

    fn flush(&self) -> Duration {
        let mut every = self.flush_every.lock();
        let started = Instant::now();
        match self.cache.flush() {
            Ok(Some(bytes)) => {
                let took = started.elapsed();
                *every = took
                    .saturating_mul(FLUSH_COST_FACTOR)
                    .clamp(FLUSH_EVERY, FLUSH_AT_MOST);
                tracing::debug!(
                    bytes,
                    elapsed_ms = took.as_millis(),
                    next_s = every.as_secs(),
                    "metadata store written"
                );
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "cannot write the metadata store"),
        }
        *every
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use std::{path::PathBuf, thread};

    use super::*;
    use crate::{
        clock::Clock,
        meta::model::Metadata,
        tasks::{AlreadyRunning, BackgroundTask, Outcome, TaskStatus},
    };

    use crate::clock::from_unix_secs as at;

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
            self.files.lock().insert(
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
            self.files.lock().remove(Path::new(rel));
        }
        /// Every file, as the catalogue would list it.
        fn listing(&self) -> Vec<File> {
            let mut files: Vec<File> = self
                .files
                .lock()
                .keys()
                .map(|p| File {
                    rel: p.to_string_lossy().into_owned(),
                    path: p.clone(),
                })
                .collect();
            files.sort_by(|a, b| a.rel.cmp(&b.rel));
            files
        }
        fn reads(&self) -> Vec<String> {
            self.reads
                .lock()
                .drain(..)
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        }
    }

    impl MetadataReader for FakeReader {
        fn read(&self, path: &Path) -> Result<Snapshot, MetaError> {
            self.reads.lock().push(path.to_owned());
            let hook = self.during_read.lock().take();
            if let Some(h) = hook {
                h();
            }
            let f = self
                .files
                .lock()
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
            let files = self.files.lock();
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
        clock: Arc<crate::clock::ManualClock>,
        reader: Arc<FakeReader>,
        worker: Arc<MetadataWorker>,
    }

    impl Rig {
        fn new(setup: impl FnOnce(&FakeReader)) -> Rig {
            let dir = crate::testutil::scratch();
            Self::in_dir(dir, setup)
        }

        fn in_dir(dir: tempfile::TempDir, setup: impl FnOnce(&FakeReader)) -> Rig {
            let clock = Arc::new(crate::clock::ManualClock::at_secs(1_000));
            let reader = Arc::new(FakeReader::default());
            setup(&reader);
            let cache = Arc::new(
                MetaCache::open(dir.path().join(crate::meta::cache::FILE_NAME), {
                    let c: Arc<dyn Clock> = Arc::<crate::clock::ManualClock>::clone(&clock);
                    c
                })
                .unwrap(),
            );
            let pass = MetaPass::new(cache, {
                let r: Arc<dyn MetadataReader> = Arc::<FakeReader>::clone(&reader);
                r
            });
            let worker = Arc::new(
                MetadataWorker::start(
                    Arc::new(pass),
                    1,
                    PathBuf::new(),
                    Arc::<crate::clock::ManualClock>::clone(&clock),
                )
                .unwrap(),
            );
            // The catalogue's replay, played by the fake disk.
            let (me, disk) = (Arc::downgrade(&worker), Arc::clone(&reader));
            worker.rescan_by(move || {
                me.upgrade().is_some_and(|w| {
                    w.all(disk.listing(), Why::Rescan);
                    true
                })
            });
            // What the catalogue's first batch would hold.
            worker.all(reader.listing(), Why::Startup);
            Rig {
                _dir: dir,
                clock,
                reader,
                worker,
            }
        }

        fn record(&self, rel: &str) -> Option<Record> {
            self.worker.pass().cache().get(rel)
        }

        fn title(&self, rel: &str) -> Option<String> {
            match self.record(rel)?.state {
                MetaState::Ready(s) => s.metadata.title.clone(),
                _ => None,
            }
        }

        fn seen(&self, rel: &str) {
            self.worker.seen(File {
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
            r.put("pro/S/c.avi", 1, Some(30), Ok("never read"));
        });
        rig.worker.wait_idle();
        assert_eq!(rig.title("pro/S/a.mp4").as_deref(), Some("A"));
        assert_eq!(rig.title("pro/S/b.mp4").as_deref(), Some("B"));
        let webm = rig.record("pro/S/c.avi").unwrap();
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
        rig.worker.pass().cache().put(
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
        rig.worker.gone("pro/new.mp4".into());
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
        let (reader, cache) = (
            Arc::clone(&rig.reader),
            Arc::clone(rig.worker.pass().cache()),
        );
        *rig.reader.during_read.lock() = Some(Box::new(move || {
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
    fn the_startup_batch_drops_records_of_files_that_are_gone() {
        let dir = crate::testutil::scratch();
        let path = dir.path().to_owned();
        let rig = Rig::in_dir(dir, |r| {
            r.put("pro/a.mp4", 1, Some(1), Ok("A"));
            r.put("pro/b.mp4", 1, Some(1), Ok("B"));
        });
        rig.worker.wait_idle();
        // A rescan by hand prunes nothing.
        rig.reader.delete("pro/a.mp4");
        rig.worker.trigger().unwrap();
        rig.worker.wait_idle();
        assert!(rig.record("pro/a.mp4").is_some());
        let Rig {
            _dir: dir, worker, ..
        } = rig;
        drop(worker);
        let file = path.join(crate::meta::cache::FILE_NAME);
        for _ in 0..100 {
            let stored =
                MetaCache::open(file.clone(), Arc::new(crate::clock::SystemClock)).unwrap();
            if stored.get("pro/b.mp4").is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let rig = Rig::in_dir(dir, |r| r.put("pro/b.mp4", 1, Some(1), Ok("B")));
        rig.worker.wait_idle();
        assert!(rig.record("pro/a.mp4").is_none());
        assert!(rig.record("pro/b.mp4").is_some());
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
        rig.clock.advance(Duration::from_secs(1_000));
        rig.worker.trigger().unwrap();
        rig.worker.wait_idle();
        assert!(
            matches!(rig.worker.status(), TaskStatus::Finished { at: t, .. } if t == at(2_000))
        );
        assert_eq!(rig.worker.id(), TaskId("metadata"));
    }

    #[test]
    fn the_store_survives_a_restart_and_nothing_is_read_again() {
        let dir = crate::testutil::scratch();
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
        let file = path.join(crate::meta::cache::FILE_NAME);
        assert!(file.is_file());
        // Give the thread a moment to finish its final flush.
        for _ in 0..100 {
            let stored =
                MetaCache::open(file.clone(), Arc::new(crate::clock::SystemClock)).unwrap();
            if stored
                .get("pro/b.mp4")
                .is_some_and(|r| matches!(r.state, MetaState::Unreadable(_)))
            {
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
