//! The change feed keeps structures derived from the file table (the search
//! index, the recommender, the background passes) in step with it. They
//! follow it through [`LibraryIndex::follow`], whose first call hands them
//! the whole table.
//!
//! Every mutation of the table is published as one [`Batch`] with a new
//! generation number. Subscribers get every batch after they subscribed, in
//! order, through an unbounded channel that works from async code and from
//! plain threads.
//!
//! Every subscriber keeps [`FileId`]s, so it subscribes with
//! [`ChangeFeed::subscribe_holding_ids`] and [`Subscription::ack`]s each
//! generation once it has applied it. A removed id is only reused after
//! every subscriber has acknowledged the removal.

use parking_lot::Mutex;
use std::{
    collections::{BTreeSet, HashMap},
    io,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::sync::mpsc;

use super::{
    LibraryIndex, Shared,
    table::{FileId, FileRecord, FileTable},
};
use crate::meta::model::Stamp;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Change {
    Added(FileId),
    Removed(FileId),
    /// Size, stamp, date added or metadata changed. The path never changes:
    /// a rename is a removal plus an addition.
    Changed(FileId),
}

#[derive(Clone, Debug)]
pub struct Batch {
    pub generation: u64,
    pub changes: Arc<[Change]>,
    /// Sent by [`Replay`] to one subscriber, not published: hand it the
    /// whole table again.
    pub replay: bool,
}

#[derive(Default)]
pub struct ChangeFeed {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    generation: u64,
    subscribers: Vec<Subscriber>,
}

struct Subscriber {
    tx: mpsc::UnboundedSender<Batch>,
    ack: Arc<AtomicU64>,
}

impl ChangeFeed {
    /// The generation of the last published batch (0 before the first).
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// Receives every batch published from now on. Removed ids stay reserved
    /// until this subscription acknowledges the batch that removed them (or
    /// is dropped).
    pub fn subscribe_holding_ids(&self) -> Subscription {
        let mut inner = self.lock();
        let (tx, rx) = mpsc::unbounded_channel();
        // Ids retired before now were never seen by this subscriber.
        let ack = Arc::new(AtomicU64::new(inner.generation));
        let weak = tx.downgrade();
        inner.subscribers.push(Subscriber {
            tx,
            ack: Arc::clone(&ack),
        });
        Subscription { rx, tx: weak, ack }
    }

    /// Publishes `changes` as the next generation and returns it. An empty
    /// batch publishes nothing and returns the current generation.
    pub(super) fn publish(&self, changes: Vec<Change>) -> u64 {
        let mut inner = self.lock();
        if changes.is_empty() {
            return inner.generation;
        }
        inner.generation += 1;
        let batch = Batch {
            generation: inner.generation,
            changes: changes.into(),
            replay: false,
        };
        // A send only fails once the receiver is gone; forget it then.
        inner
            .subscribers
            .retain(|s| s.tx.send(batch.clone()).is_ok());
        inner.generation
    }

    /// The newest generation every subscriber has acknowledged.
    pub(super) fn acked(&self) -> u64 {
        let mut inner = self.lock();
        inner.subscribers.retain(|s| !s.tx.is_closed());
        let generation = inner.generation;
        inner
            .subscribers
            .iter()
            .map(|s| s.ack.load(Ordering::Acquire))
            .fold(generation, u64::min)
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, Inner> {
        self.inner.lock()
    }
}

pub struct Subscription {
    rx: mpsc::UnboundedReceiver<Batch>,
    /// Weak, so the channel still closes when the feed goes.
    tx: mpsc::WeakUnboundedSender<Batch>,
    ack: Arc<AtomicU64>,
}

impl Subscription {
    /// For consumers on their own thread. Panics inside an async context.
    pub fn blocking_recv(&mut self) -> Option<Batch> {
        self.rx.blocking_recv()
    }

    pub fn try_recv(&mut self) -> Option<Batch> {
        self.rx.try_recv().ok()
    }

    /// Declares every batch up to `generation` applied.
    pub fn ack(&self, generation: u64) {
        self.ack.fetch_max(generation, Ordering::Release);
    }
}

/// What a [`Follower`] hears about one file.
#[derive(Clone, Debug)]
pub enum Update {
    /// New to the follower, or its stamp changed: the file on disk is new.
    Seen(FileId, FileRecord),
    /// Only what the catalogue keeps about it changed (metadata, date added).
    Touched(FileId, FileRecord),
    /// Removed, with the path it had.
    Gone(FileId, Arc<str>),
}

impl Update {
    /// The file's record now (`None`: removed), for followers that keep one.
    pub fn into_record(self) -> (FileId, Option<FileRecord>) {
        match self {
            Update::Seen(id, r) | Update::Touched(id, r) => (id, Some(r)),
            Update::Gone(id, _) => (id, None),
        }
    }
}

/// Why a [`Follower`] is called.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// What changed since the last call. Removals come first, so a moved
    /// file's old path is gone before its new one arrives.
    Changes,
    /// The first call: every file, as [`Update::Seen`]. A follower may drop
    /// whatever else it holds. Only made when the catalogue holds something
    /// (see [`LibraryIndex::follow`]).
    Startup,
    /// Every file again (perhaps none), asked for through [`Replay`]: a
    /// rescan by hand. Nothing is pruned on it.
    Replay,
}

/// Something kept in step with the catalogue by [`LibraryIndex::follow`].
/// Called on the follower's own thread, one call at a time.
pub trait Follower: Send + Sync {
    fn apply(&self, source: Source, updates: Vec<Update>);
}

/// Asks a follower's thread to hand it the whole table again
/// ([`Source::Replay`]), after the changes it has already been sent.
#[derive(Clone)]
pub struct Replay(mpsc::WeakUnboundedSender<Batch>);

impl Replay {
    /// False once the follower has stopped.
    pub fn replay(&self) -> bool {
        self.0.upgrade().is_some_and(|tx| {
            tx.send(Batch {
                generation: 0,
                changes: Arc::from([]),
                replay: true,
            })
            .is_ok()
        })
    }
}

/// Paths and stamps the follower has been told about, so a change that
/// leaves both alone is a [`Update::Touched`].
type Known = HashMap<FileId, (Arc<str>, Option<Stamp>)>;

impl LibraryIndex {
    /// Keeps `follower` in step with the catalogue on a thread named `name`:
    /// first the whole table ([`Source::Startup`]), then every change. Stops
    /// once the catalogue or the follower is dropped.
    ///
    /// An empty catalogue is what an unmounted media drive looks like, so
    /// the whole table is only handed over when it holds something: the
    /// files still arrive as changes once they are found.
    pub fn follow<F: Follower + 'static>(
        &self,
        name: &str,
        follower: &Arc<F>,
    ) -> io::Result<Replay> {
        // Batches are published under the write lock; holding the read lock
        // makes subscribing and reading one step.
        let (mut feed, mut known, first) = {
            let cat = self.shared.read();
            let feed = self.shared.feed.subscribe_holding_ids();
            let mut known = Known::new();
            let first = everything(&cat.files, &mut known);
            (feed, known, first)
        };
        let replay = Replay(feed.tx.clone());
        let shared: Weak<Shared> = Arc::downgrade(&self.shared);
        let follower: Weak<F> = Arc::downgrade(follower);
        let follower: Weak<dyn Follower> = follower;
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                if !first.is_empty() {
                    let Some(f) = follower.upgrade() else { return };
                    f.apply(Source::Startup, first);
                }
                while let Some(head) = feed.blocking_recv() {
                    let mut batches = vec![head];
                    while let Some(more) = feed.try_recv() {
                        batches.push(more);
                    }
                    let (Some(shared), Some(f)) = (shared.upgrade(), follower.upgrade()) else {
                        break;
                    };
                    let (changes, all) = {
                        let cat = shared.read();
                        let changes = changes(&cat.files, &batches, &mut known);
                        let all = batches
                            .iter()
                            .any(|b| b.replay)
                            .then(|| everything(&cat.files, &mut known));
                        (changes, all)
                    };
                    drop(shared);
                    if !changes.is_empty() {
                        f.apply(Source::Changes, changes);
                    }
                    if let Some(all) = all {
                        f.apply(Source::Replay, all);
                    }
                    // The removed ids are forgotten: they may be reused now.
                    if let Some(generation) = batches.iter().map(|b| b.generation).max() {
                        feed.ack(generation);
                    }
                }
            })?;
        Ok(replay)
    }
}

/// Every file of `table`, as [`Update::Seen`], noted in `known`.
fn everything(table: &FileTable, known: &mut Known) -> Vec<Update> {
    table
        .iter()
        .map(|(id, r)| {
            known.insert(id, (Arc::clone(&r.rel), r.stamp));
            Update::Seen(id, r.clone())
        })
        .collect()
}

/// What `batches` did to the files they name, removals first. Reading the
/// table now rather than replaying each change is safe: an id the batches
/// name still belongs to the same file, because the catalogue only reuses an
/// id after the follower has acknowledged its removal.
fn changes(table: &FileTable, batches: &[Batch], known: &mut Known) -> Vec<Update> {
    let touched: BTreeSet<FileId> = batches
        .iter()
        .flat_map(|b| b.changes.iter())
        .map(|c| match *c {
            Change::Added(id) | Change::Changed(id) | Change::Removed(id) => id,
        })
        .collect();
    let (mut gone, mut rest) = (Vec::new(), Vec::new());
    for id in touched {
        match table.get(id) {
            Some(r) => {
                let now = (Arc::clone(&r.rel), r.stamp);
                if known.get(&id) == Some(&now) {
                    rest.push(Update::Touched(id, r.clone()));
                } else {
                    known.insert(id, now);
                    rest.push(Update::Seen(id, r.clone()));
                }
            }
            None => {
                if let Some((rel, _)) = known.remove(&id) {
                    gone.push(Update::Gone(id, rel));
                }
            }
        }
    }
    gone.append(&mut rest);
    gone
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_arrive_in_order_with_generations() {
        let feed = ChangeFeed::default();
        let mut sub = feed.subscribe_holding_ids();
        assert_eq!(feed.publish(vec![Change::Added(FileId(1))]), 1);
        assert_eq!(feed.publish(Vec::new()), 1);
        assert_eq!(feed.publish(vec![Change::Removed(FileId(1))]), 2);
        let a = sub.try_recv().unwrap();
        let b = sub.try_recv().unwrap();
        assert_eq!((a.generation, b.generation), (1, 2));
        assert_eq!(&*b.changes, [Change::Removed(FileId(1))]);
        assert!(sub.try_recv().is_none());
    }

    #[test]
    fn acknowledgement_gates_on_every_subscriber() {
        let feed = ChangeFeed::default();
        let first = feed.subscribe_holding_ids();
        feed.publish(vec![Change::Added(FileId(0))]);
        assert_eq!(feed.acked(), 0);
        first.ack(1);
        assert_eq!(feed.acked(), 1);
        let second = feed.subscribe_holding_ids();
        assert_eq!(feed.acked(), 1, "a new subscriber never saw older removals");
        feed.publish(vec![Change::Removed(FileId(0))]);
        first.ack(2);
        assert_eq!(feed.acked(), 1, "the slowest subscriber gates reuse");
        second.ack(2);
        assert_eq!(feed.acked(), 2);
        feed.publish(vec![Change::Added(FileId(0))]);
        first.ack(3);
        drop(second);
        assert_eq!(
            feed.acked(),
            3,
            "a dropped subscriber no longer blocks reuse"
        );
    }

    #[test]
    fn late_subscribers_miss_earlier_batches() {
        let feed = ChangeFeed::default();
        feed.publish(vec![Change::Added(FileId(0))]);
        let mut sub = feed.subscribe_holding_ids();
        assert!(sub.try_recv().is_none());
        assert_eq!(feed.generation(), 1);
    }
}
