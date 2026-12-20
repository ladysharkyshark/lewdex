//! Background work the status panel shows: what runs, how far it got, when
//! it finished and whether it worked.
//!
//! Anything long-running implements [`BackgroundTask`] and is registered in
//! the [`TaskRegistry`] at startup. Tasks a user may start by hand (the
//! metadata scan, the similarity walk, the full library rescan and
//! generating every thumbnail, nothing per-file) say so with
//! [`BackgroundTask::triggerable`]. Every task keeps its status in a
//! [`StatusCell`]. The registry, [`api`] and the header icon only read
//! [`BackgroundTask::status`]; they never reach into a task.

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

impl Outcome {
    /// Ok, or "1 file could not be read" / "3 files could not be read":
    /// `words` are the noun, its plural and what happened.
    pub fn failures(n: u64, (one, many, what): (&str, &str, &str)) -> Outcome {
        match n {
            0 => Outcome::Ok,
            1 => Outcome::Failed(format!("1 {one} {what}")),
            n => Outcome::Failed(format!("{n} {many} {what}")),
        }
    }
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

/// [`BackgroundTask::trigger`] while a run is in progress or already queued.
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

    /// Whether a user may start a run by hand ([`Self::trigger`]).
    fn triggerable(&self) -> bool {
        false
    }

    /// Starts (or queues) a run and returns without waiting for it. Only
    /// called on a task that is [`Self::triggerable`].
    fn trigger(&self) -> Result<(), AlreadyRunning> {
        Err(AlreadyRunning)
    }
}
