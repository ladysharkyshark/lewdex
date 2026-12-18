//! Thumbnail work the status panel shows:
//!
//! - [`ThumbQueue`]: requests waiting for a generation slot, those being
//!   generated, and how the last burst went. Per-file work, so not
//!   triggerable.
//! - [`BackfillTask`]: making every thumbnail of the library up front,
//!   started by hand. Its jobs go through the same queue.

use std::{
    borrow::Cow,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use crate::clock::Clock;

use super::{
    AlreadyRunning, BackgroundTask, Outcome, StatusCell, TaskId, TaskStatus, Triggerable, cell::Run,
};

pub const THUMBNAILS: TaskId = TaskId("thumbnails");
pub const BACKFILL: TaskId = TaskId("thumbnail-backfill");

pub struct ThumbQueue {
    clock: Arc<dyn Clock>,
    state: Mutex<QueueState>,
}

#[derive(Default)]
struct QueueState {
    queued: u64,
    active: u64,
    /// Counters for the current burst: from the queue leaving empty until
    /// it is empty again.
    done: u64,
    total: u64,
    failed: u64,
    /// When the last burst ended and how many of its thumbnails failed.
    last: Option<(SystemTime, u64)>,
    failed_since_start: u64,
    /// Made in the current burst, and the time spent making them.
    made: u64,
    busy: Duration,
}

impl ThumbQueue {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            state: Mutex::new(QueueState::default()),
        }
    }

    /// A thumbnail has to be made; call before waiting for a slot.
    pub fn enter(&self) -> Waiting<'_> {
        let mut s = self.lock();
        s.queued += 1;
        s.total += 1;
        Waiting { queue: self }
    }

    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One thumbnail was made, taking `took`.
    pub fn made(&self, took: Duration) {
        let mut s = self.lock();
        s.made += 1;
        s.busy += took;
    }

    fn leave(&self, s: &mut QueueState) {
        s.done += 1;
        if s.queued == 0 && s.active == 0 {
            if s.made > 0 || s.failed > 0 {
                tracing::info!(
                    made = s.made,
                    failed = s.failed,
                    work_ms = s.busy.as_millis(),
                    "thumbnail queue drained"
                );
            }
            s.last = Some((self.clock.now(), s.failed));
            (s.done, s.total, s.failed, s.made) = (0, 0, 0, 0);
            s.busy = Duration::ZERO;
        }
    }
}

/// Waiting for a slot. Dropping it (the request went away) counts as done.
pub struct Waiting<'a> {
    queue: &'a ThumbQueue,
}

impl<'a> Waiting<'a> {
    /// Got a slot.
    pub fn start(self) -> Working<'a> {
        let queue = self.queue;
        std::mem::forget(self);
        let mut s = queue.lock();
        s.queued -= 1;
        s.active += 1;
        Working {
            queue,
            failed: false,
        }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut s = self.queue.lock();
        s.queued -= 1;
        self.queue.leave(&mut s);
    }
}

/// Holding a slot. Counts as done when dropped, failed if [`Working::fail`]
/// was called.
pub struct Working<'a> {
    queue: &'a ThumbQueue,
    failed: bool,
}

impl Working<'_> {
    pub fn fail(&mut self) {
        self.failed = true;
    }
}

impl Drop for Working<'_> {
    fn drop(&mut self) {
        let mut s = self.queue.lock();
        s.active -= 1;
        if self.failed {
            s.failed += 1;
            s.failed_since_start += 1;
        }
        self.queue.leave(&mut s);
    }
}

impl BackgroundTask for ThumbQueue {
    fn id(&self) -> TaskId {
        THUMBNAILS
    }

    fn status(&self) -> TaskStatus {
        let s = self.lock();
        if s.total > 0 {
            TaskStatus::Running {
                done: s.done,
                total: s.total,
            }
        } else if let Some((at, failed)) = s.last {
            TaskStatus::Finished {
                at,
                outcome: failed_outcome(failed),
            }
        } else {
            TaskStatus::Idle
        }
    }

    fn label(&self) -> Cow<'static, str> {
        "Thumbnails".into()
    }

    fn detail(&self) -> Option<String> {
        let s = self.lock();
        if s.total > 0 {
            Some(format!(
                "{} active, {} queued, {} failed",
                s.active, s.queued, s.failed
            ))
        } else if s.failed_since_start > 0 {
            Some(format!("{} failed since start", s.failed_since_start))
        } else {
            None
        }
    }
}

// ------------------------------------------------------------------ backfill

/// Makes every missing thumbnail of the library, started by hand.
pub struct BackfillTask {
    cell: StatusCell,
    /// Set from a trigger until that run has finished.
    requested: AtomicBool,
    /// Starts a run in the background; false if it could not be started.
    start: Box<dyn Fn() -> bool + Send + Sync>,
    /// Tallies of the current run, or of the last one once it has ended.
    tally: Mutex<Option<Tally>>,
}

/// What one thumbnail of a backfill came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Done {
    Made,
    /// Already cached.
    Cached,
    /// Could not be made now, or failed recently and is not retried yet.
    Failed,
    /// The file went away since the run listed it.
    Gone,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Tally {
    made: u64,
    cached: u64,
    failed: u64,
    gone: u64,
    total: u64,
}

impl Tally {
    fn done(&self) -> u64 {
        self.made + self.cached + self.failed + self.gone
    }
}

impl BackfillTask {
    /// `start` begins a run in the background, which calls
    /// [`BackfillTask::begin`] first thing and reports into the run it
    /// returns. It says whether the run could be started.
    pub fn new(clock: Arc<dyn Clock>, start: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            cell: StatusCell::new(clock),
            requested: AtomicBool::new(false),
            start: Box::new(start),
            tally: Mutex::new(None),
        }
    }

    /// The run a trigger started. Until [`BackfillRun::total`] it shows as
    /// running with an unknown amount of work. A new trigger is accepted once
    /// it is dropped, however it ends.
    pub fn begin(&self) -> BackfillRun<'_> {
        *self.lock() = None;
        BackfillRun {
            run: Some(self.cell.start(0)),
            task: self,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Tally>> {
        self.tally.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A backfill in progress.
pub struct BackfillRun<'a> {
    run: Option<Run<'a>>,
    task: &'a BackfillTask,
}

impl BackfillRun<'_> {
    /// How many thumbnails there are to look at.
    pub fn total(&self, total: u64) {
        *self.task.lock() = Some(Tally {
            total,
            ..Tally::default()
        });
        if let Some(run) = &self.run {
            run.progress(0, total);
        }
    }

    pub fn record(&self, done: Done) {
        let mut tally = self.task.lock();
        let Some(t) = tally.as_mut() else { return };
        match done {
            Done::Made => t.made += 1,
            Done::Cached => t.cached += 1,
            Done::Failed => t.failed += 1,
            Done::Gone => t.gone += 1,
        }
        if let Some(run) = &self.run {
            run.progress(t.done(), t.total);
        }
    }

    pub fn finish(mut self) {
        let failed = self.task.lock().map_or(0, |t| t.failed);
        if let Some(run) = self.run.take() {
            run.finish(failed_outcome(failed));
        }
    }
}

impl Drop for BackfillRun<'_> {
    fn drop(&mut self) {
        // Records the outcome (or the failure) before accepting a new trigger.
        drop(self.run.take());
        self.task.requested.store(false, Ordering::Release);
    }
}

fn failed_outcome(failed: u64) -> Outcome {
    match failed {
        0 => Outcome::Ok,
        1 => Outcome::Failed("1 thumbnail could not be made".into()),
        n => Outcome::Failed(format!("{n} thumbnails could not be made")),
    }
}

impl BackgroundTask for BackfillTask {
    fn id(&self) -> TaskId {
        BACKFILL
    }

    fn status(&self) -> TaskStatus {
        self.cell.get()
    }

    fn label(&self) -> Cow<'static, str> {
        "Generate all thumbnails".into()
    }

    fn detail(&self) -> Option<String> {
        let t = (*self.lock())?;
        Some(format!(
            "{} made, {} already there, {} failed",
            t.made, t.cached, t.failed
        ))
    }
}

impl Triggerable for BackfillTask {
    fn trigger(&self) -> Result<(), AlreadyRunning> {
        if self.requested.swap(true, Ordering::AcqRel) {
            return Err(AlreadyRunning);
        }
        // Running, with an unknown amount of work, while the library is listed.
        let listing = self.cell.start(0);
        *self.lock() = None;
        if (self.start)() {
            listing.detach();
        } else {
            listing.finish(Outcome::Failed("could not be started".into()));
            self.requested.store(false, Ordering::Release);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::clock::ManualClock;

    fn queue() -> (ThumbQueue, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::at_secs(50));
        (ThumbQueue::new(Arc::<ManualClock>::clone(&clock)), clock)
    }

    #[test]
    fn counts_a_burst_and_reports_when_it_drained() {
        let (q, clock) = queue();
        assert_eq!(q.status(), TaskStatus::Idle);
        assert_eq!(q.detail(), None);

        let a = q.enter();
        let b = q.enter();
        let c = q.enter();
        let mut a = a.start();
        assert_eq!(q.status(), TaskStatus::Running { done: 0, total: 3 });
        assert_eq!(q.detail().unwrap(), "1 active, 2 queued, 0 failed");

        a.fail();
        drop(a);
        drop(b); // request went away while waiting
        assert_eq!(q.status(), TaskStatus::Running { done: 2, total: 3 });
        assert_eq!(q.detail().unwrap(), "0 active, 1 queued, 1 failed");

        clock.advance(Duration::from_secs(10));
        drop(c.start());
        assert_eq!(
            q.status(),
            TaskStatus::Finished {
                at: SystemTime::UNIX_EPOCH + Duration::from_secs(60),
                outcome: Outcome::Failed("1 thumbnail could not be made".into())
            }
        );
        assert_eq!(q.detail().unwrap(), "1 failed since start");

        // The next burst starts from zero.
        drop(q.enter().start());
        assert_eq!(
            q.status(),
            TaskStatus::Finished {
                at: SystemTime::UNIX_EPOCH + Duration::from_secs(60),
                outcome: Outcome::Ok
            }
        );
    }

    fn backfill(accept: bool) -> (BackfillTask, Arc<std::sync::atomic::AtomicUsize>) {
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let s = Arc::clone(&starts);
        let task = BackfillTask::new(Arc::new(ManualClock::at_secs(70)), move || {
            s.fetch_add(1, Ordering::SeqCst);
            accept
        });
        (task, starts)
    }

    #[test]
    fn backfill_counts_each_thumbnail_and_takes_one_trigger_at_a_time() {
        let (task, starts) = backfill(true);
        assert_eq!(task.status(), TaskStatus::Idle);
        assert_eq!(task.detail(), None);

        assert_eq!(task.trigger(), Ok(()));
        assert_eq!(task.status(), TaskStatus::Running { done: 0, total: 0 });
        assert_eq!(task.detail(), None, "nothing counted while listing");
        assert_eq!(task.trigger(), Err(AlreadyRunning));

        let run = task.begin();
        assert_eq!(task.trigger(), Err(AlreadyRunning));
        run.total(3);
        run.record(Done::Made);
        run.record(Done::Cached);
        assert_eq!(task.status(), TaskStatus::Running { done: 2, total: 3 });
        assert_eq!(task.trigger(), Err(AlreadyRunning));
        run.record(Done::Failed);
        assert_eq!(task.detail().unwrap(), "1 made, 1 already there, 1 failed");
        run.finish();
        assert_eq!(
            task.status(),
            TaskStatus::Finished {
                at: SystemTime::UNIX_EPOCH + Duration::from_secs(70),
                outcome: Outcome::Failed("1 thumbnail could not be made".into())
            }
        );
        assert_eq!(task.detail().unwrap(), "1 made, 1 already there, 1 failed");

        assert_eq!(task.trigger(), Ok(()));
        assert_eq!(task.detail(), None, "a new run starts from zero");
        task.begin().finish();
        assert_eq!(
            task.status(),
            TaskStatus::Finished {
                at: SystemTime::UNIX_EPOCH + Duration::from_secs(70),
                outcome: Outcome::Ok
            }
        );
        assert_eq!(starts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_backfill_that_dies_or_cannot_start_frees_the_trigger() {
        let (task, _) = backfill(true);
        task.trigger().unwrap();
        drop(task.begin());
        assert_eq!(
            task.status(),
            TaskStatus::Finished {
                at: SystemTime::UNIX_EPOCH + Duration::from_secs(70),
                outcome: Outcome::Failed("stopped unexpectedly".into())
            }
        );
        assert_eq!(task.trigger(), Ok(()));

        let (task, _) = backfill(false);
        assert_eq!(task.trigger(), Ok(()));
        assert!(!task.status().is_running());
        assert_eq!(task.trigger(), Ok(()), "a failed start can be retried");
    }
}
