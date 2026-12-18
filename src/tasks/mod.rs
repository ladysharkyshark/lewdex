//! Background work the status panel shows: what runs, how far it got, when
//! it finished and whether it worked.
//!
//! Anything long-running implements [`BackgroundTask`] and is registered in
//! the [`TaskRegistry`] at startup. Tasks a user may start by hand (the
//! metadata scan, the full library rescan and generating every thumbnail,
//! nothing per-file) also
//! implement [`Triggerable`]. The registry, [`api`] and the header icon only
//! read [`BackgroundTask::status`]; they never reach into a task.

pub mod api;
mod cell;
pub mod library;
mod registry;
pub mod thumbs;

use std::{borrow::Cow, fmt, time::SystemTime};

pub use cell::StatusCell;
pub use registry::TaskRegistry;

/// Stable, URL-safe name of a task (`/api/tasks/{id}/run`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TaskId(pub &'static str);

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// How a finished run went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    /// Nothing has run yet, or the task is waiting for work.
    Idle,
    /// `total` is 0 when the amount of work isn't known.
    Running {
        done: u64,
        total: u64,
    },
    Finished {
        at: SystemTime,
        outcome: Outcome,
    },
}

impl TaskStatus {
    pub fn is_running(&self) -> bool {
        matches!(self, TaskStatus::Running { .. })
    }
}

/// [`Triggerable::trigger`] while a run is in progress or already queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlreadyRunning;

impl fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("already running")
    }
}

impl std::error::Error for AlreadyRunning {}

pub trait BackgroundTask: Send + Sync {
    fn id(&self) -> TaskId;
    fn status(&self) -> TaskStatus;

    /// Human-readable name for the panel.
    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed(self.id().0)
    }

    /// One line of extra state, e.g. "3 active, 12 queued".
    fn detail(&self) -> Option<String> {
        None
    }
}

pub trait Triggerable: BackgroundTask {
    /// Starts (or queues) a run and returns without waiting for it.
    fn trigger(&self) -> Result<(), AlreadyRunning>;
}
