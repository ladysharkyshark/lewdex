//! An in-memory value that is written to disk now and then: the skeleton
//! the metadata store and the media ID store share.
//!
//! Writers change the value under [`Flushed::write`] and then call
//! [`Flushed::changed`]; a background task calls [`Flushed::flush`], which
//! does nothing unless something changed, and tries again next time if the
//! write fails.

use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
};

use parking_lot::{Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::generation::Generation;

#[derive(Debug)]
pub struct Flushed<T> {
    value: RwLock<T>,
    dirty: AtomicBool,
    generation: Generation,
    /// One flush at a time, so an older copy never lands after a newer one.
    flushing: Mutex<()>,
}

impl<T> Flushed<T> {
    pub fn new(value: T) -> Flushed<T> {
        Flushed {
            value: RwLock::new(value),
            dirty: AtomicBool::new(false),
            generation: Generation::default(),
            flushing: Mutex::new(()),
        }
    }

    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        self.value.read()
    }

    /// The value, to change. Call [`Self::changed`] once the guard is
    /// dropped if it did change.
    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        self.value.write()
    }

    /// Marks the value as needing a flush and moves the generation.
    pub fn changed(&self) {
        self.dirty.store(true, Ordering::Release);
        self.generation.bump();
    }

    /// Moves with every [`Self::changed`].
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    #[cfg(test)]
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    /// If anything changed since the last flush: `copy` takes what is to be
    /// written under the read lock (keep it cheap), then `save` writes it
    /// with no lock held. A failed `save` leaves the value dirty. `None`:
    /// nothing to write. Blocking, as `save` is.
    pub fn flush<C, R>(
        &self,
        copy: impl FnOnce(&T) -> C,
        save: impl FnOnce(C) -> io::Result<R>,
    ) -> io::Result<Option<R>> {
        let _one_at_a_time = self.flushing.lock();
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(None);
        }
        let copied = copy(&self.read());
        let saved = save(copied);
        if saved.is_err() {
            self.dirty.store(true, Ordering::Release);
        }
        saved.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flushes_only_after_a_change_and_retries_after_a_failure() {
        let f = Flushed::new(1);
        assert_eq!(f.flush(|v| *v, Ok).unwrap(), None);
        *f.write() = 2;
        f.changed();
        assert_eq!(f.generation(), 1);
        assert!(
            f.flush(|v| *v, |_| Err::<(), _>(io::Error::other("disk full")))
                .is_err()
        );
        assert!(f.is_dirty(), "a failed flush is tried again");
        assert_eq!(f.flush(|v| *v, Ok).unwrap(), Some(2));
        assert!(!f.is_dirty());
        assert_eq!(f.flush(|v| *v, Ok).unwrap(), None);
    }
}
