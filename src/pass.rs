//! One engine for the per-file background passes: metadata, content IDs,
//! similarity features and the thumbnail backfill.
//!
//! A [`Pass`] says what a file needs ([`Pass::wanted`]), does one job
//! ([`Pass::run`]) and records the result ([`Pass::commit`]). The
//! [`Engine`] owns the rest: a thread of its own, two queues, how many jobs
//! run at once, the status panel (through a [`StatusCell`]), writing out
//! ([`Pass::flush`]) while busy and when it runs dry, following the
//! catalogue and rescans by hand.
//!
//! Work comes from three places:
//!
//! - files that changed on disk, files someone is looking at, and jobs
//!   handed over by another pass go to the **front** queue;
//! - the catalogue's first batch and a rescan by hand go to the **back**
//!   queue, behind them;
//! - removals are applied the moment they arrive ([`Pass::gone`]), so a
//!   moved file's old path is gone before its new one is looked at.
//!
//! The front queue holds a job once ([`Pass::key`]); the back queue is not
//! deduplicated, as [`Pass::run`] finds a file that is already up to date
//! cheaply.

use std::{
    borrow::Cow,
    collections::{HashSet, VecDeque},
    hash::Hash,
    io,
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures_util::future::BoxFuture;
use tokio::{sync::mpsc, task::JoinSet, time::Instant};

use crate::{
    clock::Clock,
    index::{Follower, LibraryIndex, Replay, Source, Update},
    tasks::{AlreadyRunning, BackgroundTask, Outcome, StatusCell, TaskId, TaskStatus},
};

/// A library file: its catalogue path and where it is on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub rel: String,
    pub path: PathBuf,
}

/// Why a file is offered to a pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// New or changed on disk, or someone is looking at it.
    Changed,
    /// The catalogue's first batch.
    Startup,
    /// A rescan by hand.
    Rescan,
}

/// What a finished job came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Committed {
    Ok,
    /// Counted in the outcome, worded by [`Pass::FAILED`].
    Failed,
    /// Not the file's fault (a missing tool): the queues are dropped and
    /// the run fails with this reason.
    Stop(String),
}

pub trait Pass: Send + Sync + 'static {
    type Job: Send + 'static;
    /// What makes two front-queue jobs the same.
    type Key: Eq + Hash + Send + 'static;
    type Done: Send + 'static;

    const ID: TaskId;
    /// Whether the status panel offers a rescan by hand.
    const TRIGGERABLE: bool;
    /// How failures read in the panel: one, many, and what happened, as in
    /// "1 file could not be read".
    const FAILED: (&'static str, &'static str, &'static str);

    fn label(&self) -> Cow<'static, str>;

    fn detail(&self) -> Option<String> {
        None
    }

    fn key(job: &Self::Job) -> Self::Key;

    /// What `file` needs now, if anything. On the engine's thread.
    fn wanted(&self, file: File, why: Why) -> impl IntoIterator<Item = Self::Job>;

    /// Does one job. Blocking work goes through `spawn_blocking`.
    fn run(self: Arc<Self>, job: Self::Job) -> BoxFuture<'static, Self::Done>;

    /// Records what a job came to. On the engine's thread.
    fn commit(&self, done: Self::Done) -> Committed;

    /// The file at `rel` is gone.
    fn gone(&self, _rel: &str) {}

    /// Only `keep` are in the library: the catalogue's first batch.
    fn prune(&self, _keep: &HashSet<&str>) {}

    /// Writes out what changed: whenever the engine runs dry, and while it
    /// is busy each time the gap this returns has passed.
    fn flush(&self) -> Duration;

    /// A run (from busy to idle) has ended.
    fn finished(&self) {}

    /// A rescan by hand is about to start.
    fn rescanning(&self) {}
}

enum Msg<P: Pass> {
    Seen(File),
    Gone(String),
    Job(P::Job),
    All(Vec<File>, Why),
    /// Answered once everything sent before it is done.
    #[cfg(test)]
    Idle(std::sync::mpsc::Sender<()>),
}

/// Asks for every file again; see [`Engine::rescan_by`].
type Rescan = Box<dyn Fn() -> bool + Send + Sync>;

/// A running [`Pass`]: send it work, show it in the panel, follow the
/// catalogue with it. It stops once this is dropped.
pub struct Engine<P: Pass> {
    tx: mpsc::UnboundedSender<Msg<P>>,
    pass: Arc<P>,
    cell: Arc<StatusCell>,
    /// Where catalogue paths are on disk.
    root: PathBuf,
    rescan: OnceLock<Rescan>,
    /// A rescan by hand was asked for and not planned yet.
    pending: Arc<AtomicBool>,
}

impl<P: Pass> std::fmt::Debug for Engine<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("id", &P::ID)
            .field("status", &self.cell.get())
            .finish_non_exhaustive()
    }
}

impl<P: Pass> Engine<P> {
    /// Starts `pass` on a thread of its own, running up to `jobs` jobs at
    /// once, for the library at `root`.
    pub fn start(
        pass: Arc<P>,
        jobs: usize,
        root: PathBuf,
        clock: Arc<dyn Clock>,
    ) -> io::Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let cell = Arc::new(StatusCell::new(clock));
        let pending = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            pass: Arc::clone(&pass),
            cell: Arc::clone(&cell),
            pending: Arc::clone(&pending),
            jobs: jobs.max(1),
            front: VecDeque::new(),
            front_keys: HashSet::new(),
            back: VecDeque::new(),
            busy: false,
            done: 0,
            failed: 0,
            stopped: None,
            #[cfg(test)]
            idle_waiters: Vec::new(),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        std::thread::Builder::new()
            .name(P::ID.0.into())
            .spawn(move || {
                let _guard = PanicGuard(Arc::clone(&worker.cell));
                runtime.block_on(worker.run(rx));
            })?;
        Ok(Engine {
            tx,
            pass,
            cell,
            root,
            rescan: OnceLock::new(),
            pending,
        })
    }

    pub fn pass(&self) -> &Arc<P> {
        &self.pass
    }

    /// `file` is new or changed, or someone is looking at it: to the front.
    pub fn seen(&self, file: File) {
        self.send(Msg::Seen(file));
    }

    /// The file at `rel` is gone.
    pub fn gone(&self, rel: String) {
        self.send(Msg::Gone(rel));
    }

    /// A job handed over by another pass: to the front.
    pub fn push(&self, job: P::Job) {
        self.send(Msg::Job(job));
    }

    /// Every file of the library: to the back.
    pub fn all(&self, files: Vec<File>, why: Why) {
        self.send(Msg::All(files, why));
    }

    fn send(&self, m: Msg<P>) {
        let _ = self.tx.send(m);
    }

    /// How a rescan by hand gets every file to [`Self::all`]; says whether
    /// they will come. [`Self::follow`] sets it.
    pub fn rescan_by(&self, rescan: impl Fn() -> bool + Send + Sync + 'static) {
        let _ = self.rescan.set(Box::new(rescan));
    }

    /// Follows `index` from now on: its first batch is the startup scan,
    /// its changes go to the front, and a rescan by hand replays it.
    pub fn follow(self: &Arc<Self>, index: &LibraryIndex) -> io::Result<()> {
        let replay: Replay = index.follow(&format!("{}-follower", P::ID), self)?;
        self.rescan_by(move || replay.replay());
        Ok(())
    }

    /// Blocks until everything sent so far is done.
    #[cfg(test)]
    pub fn wait_idle(&self) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.send(Msg::Idle(tx));
        let _ = rx.recv();
    }
}

impl<P: Pass> Follower for Engine<P> {
    fn apply(&self, source: Source, updates: Vec<Update>) {
        let file = |rel: &str| File {
            rel: rel.to_owned(),
            path: self.root.join(rel),
        };
        let why = match source {
            Source::Changes => {
                for u in updates {
                    match u {
                        Update::Seen(_, r) => self.seen(file(&r.rel)),
                        Update::Gone(_, rel) => self.gone(rel.to_string()),
                        Update::Touched(..) => {}
                    }
                }
                return;
            }
            Source::Startup => Why::Startup,
            Source::Replay => Why::Rescan,
        };
        let files = updates
            .into_iter()
            .filter_map(|u| match u {
                Update::Seen(_, r) => Some(file(&r.rel)),
                Update::Touched(..) | Update::Gone(..) => None,
            })
            .collect();
        self.all(files, why);
    }
}

impl<P: Pass> BackgroundTask for Engine<P> {
    fn id(&self) -> TaskId {
        P::ID
    }

    fn label(&self) -> Cow<'static, str> {
        self.pass.label()
    }

    fn status(&self) -> TaskStatus {
        self.cell.get()
    }

    fn detail(&self) -> Option<String> {
        self.pass.detail()
    }

    fn triggerable(&self) -> bool {
        P::TRIGGERABLE
    }

    /// Goes over every file again, once the current run is done.
    fn trigger(&self) -> Result<(), AlreadyRunning> {
        if self.pending.swap(true, Ordering::AcqRel) {
            return Err(AlreadyRunning);
        }
        if self.cell.get().is_running() {
            self.pending.store(false, Ordering::Release);
            return Err(AlreadyRunning);
        }
        // Running, with an unknown amount of work, until the files arrive.
        self.cell.progress(0, 0);
        self.pass.rescanning();
        if !self.rescan.get().is_some_and(|r| r()) {
            self.pending.store(false, Ordering::Release);
            self.cell
                .finish(Outcome::Failed("there is nothing to rescan".into()));
        }
        Ok(())
    }
}

/// Records a panic on the engine's thread as a failed run.
struct PanicGuard(Arc<StatusCell>);

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0
                .finish(Outcome::Failed("stopped unexpectedly".into()));
        }
    }
}

/// The engine's own state, on its thread.
struct Worker<P: Pass> {
    pass: Arc<P>,
    cell: Arc<StatusCell>,
    pending: Arc<AtomicBool>,
    jobs: usize,
    front: VecDeque<P::Job>,
    front_keys: HashSet<P::Key>,
    back: VecDeque<P::Job>,
    /// Some work was done since the engine last ran dry.
    busy: bool,
    done: u64,
    failed: u64,
    /// Why the current run stopped early.
    stopped: Option<String>,
    #[cfg(test)]
    idle_waiters: Vec<std::sync::mpsc::Sender<()>>,
}

impl<P: Pass> Worker<P> {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Msg<P>>) {
        let mut running: JoinSet<P::Done> = JoinSet::new();
        let mut flush_at = Instant::now();
        loop {
            while running.len() < self.jobs
                && let Some(job) = self.next()
            {
                if !self.busy {
                    self.busy = true;
                    flush_at = Instant::now() + self.pass.flush();
                }
                running.spawn(Arc::clone(&self.pass).run(job));
            }
            if running.is_empty() && self.front.is_empty() && self.back.is_empty() {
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
                    None => {
                        self.pass.flush();
                        return;
                    }
                },
                Some(done) = running.join_next() => {
                    if let Ok(done) = done {
                        self.finish(done, running.len());
                    }
                }
                () = tokio::time::sleep_until(flush_at) => {
                    flush_at = Instant::now() + self.pass.flush();
                }
            }
        }
    }

    fn next(&mut self) -> Option<P::Job> {
        if let Some(job) = self.front.pop_front() {
            self.front_keys.remove(&P::key(&job));
            return Some(job);
        }
        self.back.pop_front()
    }

    fn queue_front(&mut self, job: P::Job) {
        if self.front_keys.insert(P::key(&job)) {
            self.front.push_back(job);
        }
    }

    fn accept(&mut self, m: Msg<P>) {
        match m {
            Msg::Seen(file) => {
                let pass = Arc::clone(&self.pass);
                for job in pass.wanted(file, Why::Changed) {
                    self.queue_front(job);
                }
            }
            Msg::Job(job) => self.queue_front(job),
            Msg::Gone(rel) => self.pass.gone(&rel),
            Msg::All(files, why) => {
                if why == Why::Startup {
                    self.pass
                        .prune(&files.iter().map(|f| f.rel.as_str()).collect());
                }
                let listed = files.len();
                for file in files {
                    self.back.extend(self.pass.wanted(file, why));
                }
                tracing::info!(task = %P::ID, files = listed, jobs = self.back.len(), ?why, "pass planned");
                if why == Why::Rescan {
                    // Shown as running until the planned jobs are done.
                    self.busy = true;
                    self.pending.store(false, Ordering::Release);
                }
            }
            #[cfg(test)]
            Msg::Idle(tx) => self.idle_waiters.push(tx),
        }
        self.progress(0);
    }

    fn finish(&mut self, done: P::Done, running: usize) {
        self.done += 1;
        match self.pass.commit(done) {
            Committed::Ok => {}
            Committed::Failed => self.failed += 1,
            Committed::Stop(why) => {
                tracing::warn!(task = %P::ID, why, "pass stopped");
                self.stopped = Some(why);
                self.front.clear();
                self.front_keys.clear();
                self.back.clear();
            }
        }
        self.progress(running);
    }

    fn progress(&self, running: usize) {
        if self.busy || !self.front.is_empty() || !self.back.is_empty() {
            let left = (self.front.len() + self.back.len() + running) as u64;
            self.cell.progress(self.done, self.done + left);
        }
    }

    fn went_idle(&mut self) {
        if self.busy {
            self.busy = false;
            tracing::info!(task = %P::ID, done = self.done, failed = self.failed, "pass finished");
            let outcome = match self.stopped.take() {
                Some(why) => Outcome::Failed(why),
                None => Outcome::failures(self.failed, P::FAILED),
            };
            self.cell.finish(outcome);
            self.pass.finished();
            (self.done, self.failed) = (0, 0);
        }
        self.pass.flush();
        #[cfg(test)]
        for tx in self.idle_waiters.drain(..) {
            let _ = tx.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use parking_lot::Mutex;

    use super::*;
    use crate::clock::ManualClock;

    /// Jobs are file names; a name starting with "bad" fails, "stop" stops.
    #[derive(Default)]
    struct Fake {
        ran: Mutex<Vec<String>>,
        gone: Mutex<Vec<String>>,
        kept: Mutex<Vec<String>>,
        flushes: AtomicU64,
        rescans: AtomicU64,
    }

    impl Pass for Fake {
        type Job = String;
        type Key = String;
        type Done = String;
        const ID: TaskId = TaskId("fake");
        const TRIGGERABLE: bool = true;
        const FAILED: (&'static str, &'static str, &'static str) = ("file", "files", "broke");

        fn label(&self) -> Cow<'static, str> {
            "Fake".into()
        }

        fn key(job: &String) -> String {
            job.clone()
        }

        fn wanted(&self, file: File, why: Why) -> impl IntoIterator<Item = String> {
            (why != Why::Changed || !file.rel.starts_with("skip")).then_some(file.rel)
        }

        fn run(self: Arc<Self>, job: String) -> BoxFuture<'static, String> {
            Box::pin(async move {
                self.ran.lock().push(job.clone());
                job
            })
        }

        fn commit(&self, done: String) -> Committed {
            if done.starts_with("bad") {
                Committed::Failed
            } else if done.starts_with("stop") {
                Committed::Stop("no tools".into())
            } else {
                Committed::Ok
            }
        }

        fn gone(&self, rel: &str) {
            self.gone.lock().push(rel.to_owned());
        }

        fn prune(&self, keep: &HashSet<&str>) {
            let mut kept: Vec<String> = keep.iter().map(|s| (*s).to_owned()).collect();
            kept.sort();
            *self.kept.lock() = kept;
        }

        fn flush(&self) -> Duration {
            self.flushes.fetch_add(1, Ordering::Relaxed);
            Duration::from_secs(60)
        }

        fn rescanning(&self) {
            self.rescans.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn file(rel: &str) -> File {
        File {
            rel: rel.into(),
            path: rel.into(),
        }
    }

    fn engine() -> (Arc<Engine<Fake>>, Arc<Fake>) {
        let fake = Arc::new(Fake::default());
        let clock = Arc::new(ManualClock::at_secs(100));
        let e = Engine::start(Arc::clone(&fake), 1, PathBuf::new(), clock).unwrap();
        (Arc::new(e), fake)
    }

    #[test]
    fn startup_prunes_and_queues_behind_changes() {
        let (e, fake) = engine();
        e.all(vec![file("a"), file("b")], Why::Startup);
        e.seen(file("c"));
        e.seen(file("skip-me"));
        e.gone("old".into());
        e.wait_idle();
        let mut ran = fake.ran.lock().clone();
        ran.sort();
        assert_eq!(ran, ["a", "b", "c"]);
        assert_eq!(*fake.kept.lock(), ["a", "b"]);
        assert_eq!(*fake.gone.lock(), ["old"]);
        assert!(matches!(
            e.status(),
            TaskStatus::Finished {
                outcome: Outcome::Ok,
                ..
            }
        ));
        assert!(fake.flushes.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn failures_count_and_a_stop_drops_the_queue() {
        let (e, fake) = engine();
        e.all(vec![file("bad1"), file("bad2"), file("ok")], Why::Rescan);
        e.wait_idle();
        assert!(matches!(
            e.status(),
            TaskStatus::Finished { outcome: Outcome::Failed(why), .. } if why == "2 files broke"
        ));
        fake.ran.lock().clear();
        e.all(vec![file("stop"), file("never")], Why::Rescan);
        e.wait_idle();
        assert_eq!(*fake.ran.lock(), ["stop"]);
        assert!(matches!(
            e.status(),
            TaskStatus::Finished { outcome: Outcome::Failed(why), .. } if why == "no tools"
        ));
    }

    #[test]
    fn a_rescan_by_hand_runs_once_at_a_time() {
        let (e, fake) = engine();
        assert!(
            e.trigger().is_ok(),
            "nothing to rescan by is a failed run, not an error"
        );
        assert!(matches!(
            e.status(),
            TaskStatus::Finished {
                outcome: Outcome::Failed(_),
                ..
            }
        ));
        let me = Arc::downgrade(&e);
        e.rescan_by(move || {
            me.upgrade()
                .is_some_and(|e| e.tx.send(Msg::All(vec![file("x")], Why::Rescan)).is_ok())
        });
        // Planned but not yet idle: a second trigger is refused.
        e.trigger().unwrap();
        if e.status().is_running() {
            assert_eq!(e.trigger(), Err(AlreadyRunning));
        }
        e.wait_idle();
        assert!(e.trigger().is_ok());
        e.wait_idle();
        assert!(fake.rescans.load(Ordering::Relaxed) >= 2);
        assert_eq!(fake.ran.lock().iter().filter(|r| *r == "x").count(), 2);
        assert!(e.triggerable());
    }
}
