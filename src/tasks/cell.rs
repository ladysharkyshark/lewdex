use std::sync::{Arc, Mutex, MutexGuard};

use crate::clock::Clock;

use super::{Outcome, TaskStatus};

/// The bookkeeping most tasks need: a [`TaskStatus`] behind a lock, moved
/// along by whoever does the work and read by the registry.
pub struct StatusCell {
    status: Mutex<TaskStatus>,
    clock: Arc<dyn Clock>,
}

impl StatusCell {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            status: Mutex::new(TaskStatus::Idle),
            clock,
        }
    }

    pub fn get(&self) -> TaskStatus {
        self.lock().clone()
    }

    /// Marks the task running and returns a guard that records the outcome.
    /// Dropping the guard without [`Run::finish`] (a panic, an early return)
    /// records a failure, so the panel never shows a dead run as running.
    pub fn start(&self, total: u64) -> Run<'_> {
        *self.lock() = TaskStatus::Running { done: 0, total };
        Run {
            cell: self,
            finished: false,
        }
    }

    /// Records a run that ended at the clock's current time.
    pub fn finish(&self, outcome: Outcome) {
        let at = self.clock.now();
        *self.lock() = TaskStatus::Finished { at, outcome };
    }

    fn lock(&self) -> MutexGuard<'_, TaskStatus> {
        // A status is always valid on its own; a panic elsewhere can't break it.
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A run in progress; see [`StatusCell::start`].
#[must_use = "dropping the run records it as failed"]
pub struct Run<'a> {
    cell: &'a StatusCell,
    finished: bool,
}

impl Run<'_> {
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "for passes that know their size, like the metadata scan"
        )
    )]
    pub fn progress(&self, done: u64, total: u64) {
        *self.cell.lock() = TaskStatus::Running { done, total };
    }

    pub fn finish(mut self, outcome: Outcome) {
        self.finished = true;
        self.cell.finish(outcome);
    }

    /// Leaves the status running; someone else will finish it.
    pub fn detach(mut self) {
        self.finished = true;
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.cell
                .finish(Outcome::Failed("stopped unexpectedly".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::clock::ManualClock;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn runs_progress_and_finish_at_clock_time() {
        let clock = Arc::new(ManualClock::at_secs(100));
        let cell = StatusCell::new(Arc::<ManualClock>::clone(&clock));
        assert_eq!(cell.get(), TaskStatus::Idle);

        let run = cell.start(10);
        assert_eq!(cell.get(), TaskStatus::Running { done: 0, total: 10 });
        run.progress(4, 10);
        assert_eq!(cell.get(), TaskStatus::Running { done: 4, total: 10 });
        clock.advance(Duration::from_secs(5));
        run.finish(Outcome::Ok);
        assert_eq!(
            cell.get(),
            TaskStatus::Finished {
                at: at(105),
                outcome: Outcome::Ok
            }
        );
    }

    #[test]
    fn abandoned_run_is_a_failure() {
        let cell = StatusCell::new(Arc::new(ManualClock::at_secs(7)));
        drop(cell.start(0));
        assert_eq!(
            cell.get(),
            TaskStatus::Finished {
                at: at(7),
                outcome: Outcome::Failed("stopped unexpectedly".into())
            }
        );
    }

    #[test]
    fn panicking_worker_does_not_leave_it_running() {
        let cell = StatusCell::new(Arc::new(ManualClock::at_secs(7)));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _run = cell.start(3);
            panic!("worker died");
        }));
        assert!(result.is_err());
        assert!(matches!(
            cell.get(),
            TaskStatus::Finished {
                outcome: Outcome::Failed(_),
                ..
            }
        ));
    }
}
