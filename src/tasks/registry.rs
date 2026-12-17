use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use serde::Serialize;
use tokio::sync::watch;

use super::{AlreadyRunning, BackgroundTask, Outcome, TaskStatus, Triggerable};

/// Every background task, in the order the panel lists them.
///
/// Built once at startup, then shared. Status is pulled from the tasks, never
/// pushed, so a task needs nothing beyond the [`BackgroundTask`] trait; while
/// anyone listens on [`TaskRegistry::subscribe`], [`TaskRegistry::publish_while_watched`]
/// polls and sends a new [`Snapshot`] whenever something changed.
pub struct TaskRegistry {
    entries: Vec<Entry>,
    updates: watch::Sender<Arc<Snapshot>>,
}

enum Entry {
    Plain(Arc<dyn BackgroundTask>),
    Triggerable(Arc<dyn Triggerable>),
}

impl Entry {
    fn task(&self) -> &dyn BackgroundTask {
        match self {
            Entry::Plain(t) => t.as_ref(),
            Entry::Triggerable(t) => t.as_ref(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TriggerError {
    /// No task by that id, or one that can't be started by hand.
    NotTriggerable,
    AlreadyRunning,
}

impl From<AlreadyRunning> for TriggerError {
    fn from(_: AlreadyRunning) -> Self {
        TriggerError::AlreadyRunning
    }
}

/// What `/api/status` returns and the event stream sends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    /// Whether anything is running (the header icon spins).
    pub busy: bool,
    pub tasks: Vec<TaskView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TaskView {
    pub id: &'static str,
    pub label: String,
    pub detail: Option<String>,
    pub triggerable: bool,
    #[serde(flatten)]
    pub state: StateView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum StateView {
    Idle,
    /// `total` 0: unknown amount of work.
    Running {
        done: u64,
        total: u64,
    },
    /// `at`: milliseconds since the Unix epoch; `error` set when it failed.
    Finished {
        at: u64,
        error: Option<String>,
    },
}

impl From<TaskStatus> for StateView {
    fn from(status: TaskStatus) -> Self {
        match status {
            TaskStatus::Idle => StateView::Idle,
            TaskStatus::Running { done, total } => StateView::Running { done, total },
            TaskStatus::Finished { at, outcome } => StateView::Finished {
                at: at
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                error: match outcome {
                    Outcome::Ok => None,
                    Outcome::Failed(e) => Some(e),
                },
            },
        }
    }
}

impl Default for TaskRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskRegistry {
    pub fn new() -> Self {
        let empty = Snapshot {
            busy: false,
            tasks: Vec::new(),
        };
        Self {
            entries: Vec::new(),
            updates: watch::Sender::new(Arc::new(empty)),
        }
    }

    /// Adds a task the panel shows but nobody can start.
    ///
    /// # Panics
    /// If a task with the same id is already registered.
    pub fn register(&mut self, task: Arc<dyn BackgroundTask>) {
        self.push(Entry::Plain(task));
    }

    /// Adds a task that `POST /api/tasks/{id}/run` can start.
    ///
    /// # Panics
    /// If a task with the same id is already registered.
    pub fn register_triggerable(&mut self, task: Arc<dyn Triggerable>) {
        self.push(Entry::Triggerable(task));
    }

    fn push(&mut self, entry: Entry) {
        let id = entry.task().id();
        assert!(
            self.entries.iter().all(|e| e.task().id() != id),
            "background task {id} registered twice"
        );
        self.entries.push(entry);
        self.updates.send_replace(Arc::new(self.snapshot()));
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut busy = false;
        let tasks: Vec<TaskView> = self
            .entries
            .iter()
            .map(|entry| {
                let task = entry.task();
                let status = task.status();
                busy |= status.is_running();
                TaskView {
                    id: task.id().0,
                    label: task.label().into_owned(),
                    detail: task.detail(),
                    triggerable: matches!(entry, Entry::Triggerable(_)),
                    state: status.into(),
                }
            })
            .collect();
        Snapshot { busy, tasks }
    }

    pub fn trigger(&self, id: &str) -> Result<(), TriggerError> {
        let task = self
            .entries
            .iter()
            .find_map(|e| match e {
                Entry::Triggerable(t) if t.id().0 == id => Some(t),
                _ => None,
            })
            .ok_or(TriggerError::NotTriggerable)?;
        task.trigger()?;
        tracing::info!(task = id, "background task triggered");
        self.publish();
        Ok(())
    }

    /// Event streams open right now.
    pub fn listeners(&self) -> usize {
        self.updates.receiver_count()
    }

    /// A receiver that sees the latest snapshot now and every change after.
    pub fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.publish();
        let mut rx = self.updates.subscribe();
        rx.mark_changed();
        rx
    }

    /// Sends a fresh snapshot to subscribers if it differs from the last one.
    pub fn publish(&self) {
        let next = self.snapshot();
        self.updates.send_if_modified(|current| {
            if **current == next {
                false
            } else {
                *current = Arc::new(next);
                true
            }
        });
    }

    /// Polls the tasks every `every` while at least one subscriber exists.
    /// Runs forever; spawn it once.
    pub async fn publish_while_watched(self: Arc<Self>, every: Duration) {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if self.updates.receiver_count() > 0 {
                self.publish();
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use std::{
        borrow::Cow,
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };

    use super::*;
    use crate::tasks::TaskId;

    /// A task whose status the test sets directly.
    pub struct Fake {
        pub id: &'static str,
        pub status: Mutex<TaskStatus>,
        pub busy: AtomicBool,
    }

    impl Fake {
        pub fn new(id: &'static str) -> Arc<Self> {
            Arc::new(Self {
                id,
                status: Mutex::new(TaskStatus::Idle),
                busy: AtomicBool::new(false),
            })
        }

        pub fn set(&self, s: TaskStatus) {
            *self.status.lock().unwrap() = s;
        }
    }

    impl BackgroundTask for Fake {
        fn id(&self) -> TaskId {
            TaskId(self.id)
        }
        fn status(&self) -> TaskStatus {
            self.status.lock().unwrap().clone()
        }
        fn label(&self) -> Cow<'static, str> {
            Cow::Owned(format!("Fake {}", self.id))
        }
    }

    impl Triggerable for Fake {
        fn trigger(&self) -> Result<(), AlreadyRunning> {
            if self.busy.swap(true, Ordering::SeqCst) {
                return Err(AlreadyRunning);
            }
            self.set(TaskStatus::Running { done: 0, total: 0 });
            Ok(())
        }
    }

    pub fn registry() -> (TaskRegistry, Arc<Fake>, Arc<Fake>) {
        let (plain, trig) = (Fake::new("plain"), Fake::new("trig"));
        let mut reg = TaskRegistry::new();
        reg.register(Arc::<Fake>::clone(&plain));
        reg.register_triggerable(Arc::<Fake>::clone(&trig));
        (reg, plain, trig)
    }

    #[test]
    fn snapshot_lists_tasks_in_order_and_flags_busy() {
        let (reg, plain, _) = registry();
        let snap = reg.snapshot();
        assert!(!snap.busy);
        assert_eq!(
            snap.tasks
                .iter()
                .map(|t| (t.id, t.triggerable))
                .collect::<Vec<_>>(),
            [("plain", false), ("trig", true)]
        );
        assert_eq!(snap.tasks[0].label, "Fake plain");

        plain.set(TaskStatus::Running { done: 1, total: 2 });
        assert!(reg.snapshot().busy);
    }

    #[test]
    fn serializes_states_for_the_client() {
        let (reg, plain, trig) = registry();
        plain.set(TaskStatus::Finished {
            at: SystemTime::UNIX_EPOCH + Duration::from_millis(1500),
            outcome: Outcome::Failed("disk on fire".into()),
        });
        trig.set(TaskStatus::Running { done: 3, total: 0 });
        let json = serde_json::to_value(reg.snapshot()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "busy": true,
                "tasks": [
                    {"id": "plain", "label": "Fake plain", "detail": null, "triggerable": false,
                     "state": "finished", "at": 1500, "error": "disk on fire"},
                    {"id": "trig", "label": "Fake trig", "detail": null, "triggerable": true,
                     "state": "running", "done": 3, "total": 0},
                ]
            })
        );
    }

    #[test]
    fn only_triggerable_tasks_can_be_triggered_once() {
        let (reg, _, trig) = registry();
        assert_eq!(reg.trigger("plain"), Err(TriggerError::NotTriggerable));
        assert_eq!(reg.trigger("nope"), Err(TriggerError::NotTriggerable));
        assert_eq!(reg.trigger("trig"), Ok(()));
        assert!(trig.status().is_running());
        assert_eq!(reg.trigger("trig"), Err(TriggerError::AlreadyRunning));
    }

    #[test]
    #[should_panic(expected = "registered twice")]
    fn duplicate_ids_are_rejected() {
        let mut reg = TaskRegistry::new();
        reg.register(Fake::new("a"));
        reg.register(Fake::new("a"));
    }

    #[tokio::test]
    async fn subscribers_see_current_state_then_changes_only() {
        let (reg, plain, _) = registry();
        let mut rx = reg.subscribe();
        assert!(
            rx.has_changed().unwrap(),
            "first state is delivered at once"
        );
        assert!(!rx.borrow_and_update().busy);

        reg.publish();
        assert!(!rx.has_changed().unwrap(), "no change, no event");

        plain.set(TaskStatus::Running { done: 0, total: 0 });
        reg.publish();
        assert!(rx.has_changed().unwrap());
        assert!(rx.borrow_and_update().busy);
    }

    #[tokio::test(start_paused = true)]
    async fn polls_only_while_watched() {
        let (reg, plain, _) = registry();
        let reg = Arc::new(reg);
        tokio::spawn(Arc::clone(&reg).publish_while_watched(Duration::from_secs(1)));
        let mut rx = reg.subscribe();
        rx.borrow_and_update();

        plain.set(TaskStatus::Running { done: 0, total: 0 });
        tokio::time::timeout(Duration::from_secs(5), rx.changed())
            .await
            .expect("poller noticed the change")
            .unwrap();
        assert!(rx.borrow().busy);
    }
}
