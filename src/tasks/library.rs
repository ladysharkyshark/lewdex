//! The library index's background work: incremental updates and hourly
//! reconciliation, the filesystem watcher, and the full rescan a user can
//! start by hand. The index worker (`crate::index`) drives all three.

use std::{
    borrow::Cow,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

use crate::clock::Clock;

use super::{
    AlreadyRunning, BackgroundTask, Outcome, StatusCell, TaskId, TaskStatus, Triggerable, cell::Run,
};

pub const SCAN: TaskId = TaskId("library-scan");
pub const WATCHER: TaskId = TaskId("watcher");
pub const RESCAN: TaskId = TaskId("rescan");

/// Everything the index worker reports into.
#[derive(Clone)]
pub struct IndexTasks {
    pub scan: Arc<ScanTask>,
    pub watcher: Arc<WatcherTask>,
    pub rescan: Arc<RescanTask>,
}

impl IndexTasks {
    /// `request_rescan` asks the index worker for a full rescan and says
    /// whether the worker is still there to receive it.
    pub fn new(
        clock: &Arc<dyn Clock>,
        request_rescan: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            scan: Arc::new(ScanTask {
                cell: StatusCell::new(Arc::clone(clock)),
                last: Mutex::new(None),
            }),
            watcher: Arc::new(WatcherTask {
                clock: Arc::clone(clock),
                state: Mutex::new(WatcherState::default()),
            }),
            rescan: Arc::new(RescanTask {
                cell: StatusCell::new(Arc::clone(clock)),
                requested: AtomicBool::new(false),
                request: Box::new(request_rescan),
            }),
        }
    }
}

// ------------------------------------------------------------------ scan

/// The initial scan, incremental updates after filesystem events, and the
/// hourly reconciliation. Runs on its own; not triggerable.
pub struct ScanTask {
    cell: StatusCell,
    last: Mutex<Option<Cow<'static, str>>>,
}

impl ScanTask {
    /// `what` describes the pass, e.g. "Hourly reconciliation".
    pub fn start(&self, what: impl Into<Cow<'static, str>>) -> Run<'_> {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(what.into());
        self.cell.start(0)
    }
}

impl BackgroundTask for ScanTask {
    fn id(&self) -> TaskId {
        SCAN
    }
    fn status(&self) -> TaskStatus {
        self.cell.get()
    }
    fn label(&self) -> Cow<'static, str> {
        "Library scan".into()
    }
    fn detail(&self) -> Option<String> {
        self.last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
            .map(str::to_owned)
    }
}

// ------------------------------------------------------------------ watcher

/// Health of the filesystem watcher. Never "running": it is either quietly
/// watching (finished at its last event) or broken.
pub struct WatcherTask {
    clock: Arc<dyn Clock>,
    state: Mutex<WatcherState>,
}

#[derive(Default)]
struct WatcherState {
    last_event: Option<SystemTime>,
    /// Set when the watcher reported an error; cleared by the next event
    /// unless the watcher could not be set up at all.
    error: Option<(SystemTime, String)>,
    unavailable: bool,
}

impl WatcherTask {
    /// The watcher could not be created or attached; nothing will clear this.
    pub fn unavailable(&self, error: &str) {
        let mut s = self.lock();
        s.unavailable = true;
        s.error = Some((self.clock.now(), format!("unavailable: {error}")));
    }

    pub fn error(&self, error: &str) {
        let mut s = self.lock();
        if !s.unavailable {
            s.error = Some((self.clock.now(), error.to_owned()));
        }
    }

    pub fn event(&self) {
        let mut s = self.lock();
        s.last_event = Some(self.clock.now());
        if !s.unavailable {
            s.error = None;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WatcherState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl BackgroundTask for WatcherTask {
    fn id(&self) -> TaskId {
        WATCHER
    }
    fn status(&self) -> TaskStatus {
        let s = self.lock();
        match (&s.error, s.last_event) {
            (Some((at, e)), _) => TaskStatus::Finished {
                at: *at,
                outcome: Outcome::Failed(e.clone()),
            },
            (None, Some(at)) => TaskStatus::Finished {
                at,
                outcome: Outcome::Ok,
            },
            (None, None) => TaskStatus::Idle,
        }
    }
    fn label(&self) -> Cow<'static, str> {
        "File watcher".into()
    }
    fn detail(&self) -> Option<String> {
        let s = self.lock();
        Some(
            if s.unavailable {
                "Not watching; changes show up at the hourly reconciliation"
            } else if s.error.is_some() {
                "Error; a full reconciliation was scheduled"
            } else {
                "Watching for changes"
            }
            .to_owned(),
        )
    }
}

// ------------------------------------------------------------------ rescan

/// A full walk of the library, started by hand.
pub struct RescanTask {
    cell: StatusCell,
    /// Set from a trigger until that run has finished.
    requested: AtomicBool,
    request: Box<dyn Fn() -> bool + Send + Sync>,
}

impl RescanTask {
    /// Called by the index worker when it starts the requested rescan.
    /// The run counts as in progress until the returned guard is finished.
    pub fn start(&self) -> RescanRun<'_> {
        RescanRun {
            run: Some(self.cell.start(0)),
            task: self,
        }
    }
}

/// A requested rescan in progress; a new trigger is accepted once it ends.
pub struct RescanRun<'a> {
    run: Option<Run<'a>>,
    task: &'a RescanTask,
}

impl RescanRun<'_> {
    pub fn finish(mut self, outcome: Outcome) {
        if let Some(run) = self.run.take() {
            run.finish(outcome);
        }
    }
}

impl Drop for RescanRun<'_> {
    fn drop(&mut self) {
        // Records the outcome (or the failure) before accepting a new trigger.
        drop(self.run.take());
        self.task.requested.store(false, Ordering::Release);
    }
}

impl BackgroundTask for RescanTask {
    fn id(&self) -> TaskId {
        RESCAN
    }
    fn status(&self) -> TaskStatus {
        self.cell.get()
    }
    fn label(&self) -> Cow<'static, str> {
        "Full library rescan".into()
    }
}

impl Triggerable for RescanTask {
    fn trigger(&self) -> Result<(), AlreadyRunning> {
        if self.requested.swap(true, Ordering::AcqRel) {
            return Err(AlreadyRunning);
        }
        // Shown as running while it waits for the worker's current pass.
        let queued = self.cell.start(0);
        if (self.request)() {
            queued.detach();
        } else {
            queued.finish(Outcome::Failed("the library index is not running".into()));
            self.requested.store(false, Ordering::Release);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::atomic::AtomicUsize, time::Duration};

    use super::*;
    use crate::clock::ManualClock;

    fn tasks(accept: bool) -> (IndexTasks, Arc<AtomicUsize>, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::at_secs(1000));
        let requests = Arc::new(AtomicUsize::new(0));
        let r = Arc::clone(&requests);
        let dyn_clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(&clock);
        let t = IndexTasks::new(&dyn_clock, move || {
            r.fetch_add(1, Ordering::SeqCst);
            accept
        });
        (t, requests, clock)
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn rescan_rejects_triggers_until_the_run_ends() {
        let (t, requests, _) = tasks(true);
        assert_eq!(t.rescan.status(), TaskStatus::Idle);
        assert_eq!(t.rescan.trigger(), Ok(()));
        assert!(t.rescan.status().is_running(), "queued shows as running");
        assert_eq!(t.rescan.trigger(), Err(AlreadyRunning));

        let run = t.rescan.start();
        assert_eq!(t.rescan.trigger(), Err(AlreadyRunning));
        run.finish(Outcome::Ok);
        assert_eq!(
            t.rescan.status(),
            TaskStatus::Finished {
                at: at(1000),
                outcome: Outcome::Ok
            }
        );
        assert_eq!(t.rescan.trigger(), Ok(()));
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn rescan_without_a_worker_fails_and_can_be_retried() {
        let (t, _, _) = tasks(false);
        assert_eq!(t.rescan.trigger(), Ok(()));
        assert!(matches!(
            t.rescan.status(),
            TaskStatus::Finished {
                outcome: Outcome::Failed(_),
                ..
            }
        ));
        assert_eq!(t.rescan.trigger(), Ok(()));
    }

    #[test]
    fn abandoned_rescan_is_failed_and_releases_the_trigger() {
        let (t, _, _) = tasks(true);
        t.rescan.trigger().unwrap();
        drop(t.rescan.start());
        assert!(matches!(
            t.rescan.status(),
            TaskStatus::Finished {
                outcome: Outcome::Failed(_),
                ..
            }
        ));
        assert_eq!(t.rescan.trigger(), Ok(()));
    }

    #[test]
    fn watcher_reports_health() {
        let (t, _, clock) = tasks(true);
        assert_eq!(t.watcher.status(), TaskStatus::Idle);
        t.watcher.event();
        assert_eq!(
            t.watcher.status(),
            TaskStatus::Finished {
                at: at(1000),
                outcome: Outcome::Ok
            }
        );
        clock.advance(Duration::from_secs(1));
        t.watcher.error("queue overflow");
        assert_eq!(
            t.watcher.status(),
            TaskStatus::Finished {
                at: at(1001),
                outcome: Outcome::Failed("queue overflow".into())
            }
        );
        clock.advance(Duration::from_secs(1));
        t.watcher.event();
        assert_eq!(
            t.watcher.status(),
            TaskStatus::Finished {
                at: at(1002),
                outcome: Outcome::Ok
            }
        );
    }

    #[test]
    fn unavailable_watcher_stays_failed() {
        let (t, _, _) = tasks(true);
        t.watcher.unavailable("no inotify");
        t.watcher.event();
        assert!(matches!(
            t.watcher.status(),
            TaskStatus::Finished { outcome: Outcome::Failed(e), .. } if e.contains("no inotify")
        ));
        assert!(t.watcher.detail().unwrap().contains("hourly"));
    }

    #[test]
    fn scan_describes_its_last_pass() {
        let (t, _, _) = tasks(true);
        assert_eq!(t.scan.detail(), None);
        let run = t.scan.start("Hourly reconciliation");
        assert!(t.scan.status().is_running());
        run.finish(Outcome::Ok);
        assert_eq!(t.scan.detail().as_deref(), Some("Hourly reconciliation"));
    }
}
