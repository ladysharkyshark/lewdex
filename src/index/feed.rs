//! The change feed keeps structures derived from the file table (the search
//! index, the metadata worker) in step with it.
//!
//! Every mutation of the table is published as one [`Batch`] with a new
//! generation number. Subscribers get every batch after they subscribed, in
//! order, through an unbounded channel that works from async code and from
//! plain threads.
//!
//! Subscribers that store [`FileId`]s (the search index) subscribe with
//! [`ChangeFeed::subscribe_holding_ids`] and [`Subscription::ack`] each
//! generation once they have applied it. A removed id is only reused after
//! every such subscriber has acknowledged the removal.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use tokio::sync::mpsc;

use super::table::FileId;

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
    ack: Option<Arc<AtomicU64>>,
}

impl ChangeFeed {
    /// The generation of the last published batch (0 before the first).
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// Receives every batch published from now on.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "for the search index, which lands separately")
    )]
    pub fn subscribe(&self) -> Subscription {
        self.add(false)
    }

    /// Like [`ChangeFeed::subscribe`], for consumers that keep [`FileId`]s:
    /// removed ids stay reserved until this subscription acknowledges the
    /// batch that removed them (or is dropped).
    pub fn subscribe_holding_ids(&self) -> Subscription {
        self.add(true)
    }

    fn add(&self, holds_ids: bool) -> Subscription {
        let mut inner = self.lock();
        let (tx, rx) = mpsc::unbounded_channel();
        // Ids retired before now were never seen by this subscriber.
        let ack = holds_ids.then(|| Arc::new(AtomicU64::new(inner.generation)));
        inner.subscribers.push(Subscriber {
            tx,
            ack: ack.clone(),
        });
        Subscription { rx, ack }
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
        };
        // A send only fails once the receiver is gone; forget it then.
        inner
            .subscribers
            .retain(|s| s.tx.send(batch.clone()).is_ok());
        inner.generation
    }

    /// The newest generation every id-holding subscriber has acknowledged.
    pub(super) fn acked(&self) -> u64 {
        let mut inner = self.lock();
        inner.subscribers.retain(|s| !s.tx.is_closed());
        let generation = inner.generation;
        inner
            .subscribers
            .iter()
            .filter_map(|s| s.ack.as_ref())
            .map(|a| a.load(Ordering::Acquire))
            .fold(generation, u64::min)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Subscription {
    rx: mpsc::UnboundedReceiver<Batch>,
    ack: Option<Arc<AtomicU64>>,
}

impl Subscription {
    #[expect(dead_code, reason = "for the search index, which lands separately")]
    pub async fn recv(&mut self) -> Option<Batch> {
        self.rx.recv().await
    }

    /// For consumers on their own thread. Panics inside an async context.
    pub fn blocking_recv(&mut self) -> Option<Batch> {
        self.rx.blocking_recv()
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "for the search index, which lands separately")
    )]
    pub fn try_recv(&mut self) -> Option<Batch> {
        self.rx.try_recv().ok()
    }

    /// Declares every batch up to `generation` applied. A no-op for
    /// subscriptions that don't hold ids.
    pub fn ack(&self, generation: u64) {
        if let Some(ack) = &self.ack {
            ack.fetch_max(generation, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_arrive_in_order_with_generations() {
        let feed = ChangeFeed::default();
        let mut sub = feed.subscribe();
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
    fn acknowledgement_gates_only_on_id_holders() {
        let feed = ChangeFeed::default();
        let _plain = feed.subscribe();
        feed.publish(vec![Change::Added(FileId(0))]);
        assert_eq!(feed.acked(), 1);
        let holder = feed.subscribe_holding_ids();
        assert_eq!(feed.acked(), 1, "a new holder never saw older removals");
        feed.publish(vec![Change::Removed(FileId(0))]);
        assert_eq!(feed.acked(), 1);
        holder.ack(2);
        assert_eq!(feed.acked(), 2);
        feed.publish(vec![Change::Added(FileId(0))]);
        drop(holder);
        assert_eq!(feed.acked(), 3, "a dropped holder no longer blocks reuse");
    }

    #[test]
    fn late_subscribers_miss_earlier_batches() {
        let feed = ChangeFeed::default();
        feed.publish(vec![Change::Added(FileId(0))]);
        let mut sub = feed.subscribe();
        assert!(sub.try_recv().is_none());
        assert_eq!(feed.generation(), 1);
    }
}
