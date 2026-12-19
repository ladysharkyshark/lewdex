//! "Something changed" counters, so a reader holding a result derived from a
//! store can tell whether it is stale: remember [`Generation::get`] when
//! building it, compare later.

use std::sync::atomic::{AtomicU64, Ordering};

/// A counter bumped on every change.
#[derive(Debug, Default)]
pub struct Generation(AtomicU64);

impl Generation {
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    /// Records a change. Call it after the change is visible to readers, so
    /// one that sees the new generation also sees the change.
    pub fn bump(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

/// A [`Generation`] that readers only see move when the writer says so:
/// [`Published::changed`] on every change, [`Published::publish`] to bump
/// the visible generation once for everything since the last publish. For a
/// store whose readers rebuild something costly on every new generation.
#[derive(Debug, Default)]
pub struct Published {
    changes: AtomicU64,
    published: AtomicU64,
    visible: Generation,
}

impl Published {
    pub fn changed(&self) {
        self.changes.fetch_add(1, Ordering::Release);
    }

    /// Bumps the visible generation if anything changed since the last
    /// call; says whether it did.
    pub fn publish(&self) -> bool {
        let changes = self.changes.load(Ordering::Acquire);
        if self.published.swap(changes, Ordering::AcqRel) == changes {
            return false;
        }
        self.visible.bump();
        true
    }

    /// The visible generation.
    pub fn get(&self) -> u64 {
        self.visible.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generation_moves_on_every_bump() {
        let g = Generation::default();
        let before = g.get();
        g.bump();
        assert_ne!(g.get(), before);
    }

    #[test]
    fn published_changes_show_once_per_publish() {
        let p = Published::default();
        let start = p.get();
        p.changed();
        p.changed();
        assert_eq!(p.get(), start, "not visible before publishing");
        assert!(p.publish());
        let after = p.get();
        assert_ne!(after, start);
        assert!(!p.publish(), "nothing new");
        assert_eq!(p.get(), after);
    }
}
