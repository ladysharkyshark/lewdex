//! The thumbnail queue: requests waiting for a generation slot, those being
//! generated, and how the last burst went. Per-file work, so not triggerable.

use std::{
    borrow::Cow,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime},
};

use crate::clock::Clock;

use super::{BackgroundTask, Outcome, TaskId, TaskStatus};

pub const THUMBNAILS: TaskId = TaskId("thumbnails");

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
                outcome: match failed {
                    0 => Outcome::Ok,
                    1 => Outcome::Failed("1 thumbnail could not be made".into()),
                    n => Outcome::Failed(format!("{n} thumbnails could not be made")),
                },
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
}
