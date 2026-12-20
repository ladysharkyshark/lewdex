//! A snapshot plus a log: a set of records kept as one [`snapshot`] of all
//! of them, with every later change appended to a [`log`] beside it.
//!
//! A store that changes a few records at a time but holds many uses this so a
//! change costs one appended frame instead of a rewrite of everything. Now
//! and then the caller [folds](Journal::fold) the two: it writes a new
//! snapshot of every record and empties the log.
//!
//! The snapshot holds a `Vec<T>` and the log one `T` per frame, both for the
//! same [`Store`]. What a `T` means (a whole record, a removal, ...) is up to
//! the caller, who replays [`Opened::entries`] in order, later ones winning.
//! A crash between the two writes of a fold leaves the new snapshot and the
//! old log, so replaying a `T` twice must change nothing.
//!
//! ```
//! use vaultfile::{Store, journal};
//!
//! const NOTES: Store = Store::new(*b"PVNOTES\0", 1);
//!
//! # fn main() -> Result<(), vaultfile::Error> {
//! let dir = tempfile::tempdir()?;
//! let (snap, log) = (dir.path().join("notes.bin"), dir.path().join("notes.log"));
//!
//! let mut opened = journal::open::<String>(&snap, &log, &NOTES, vaultfile::PRIVATE)?;
//! assert!(opened.entries.is_empty());
//! opened.journal.append(["one".to_owned(), "two".to_owned()].iter())?;
//! drop(opened);
//!
//! let mut opened = journal::open::<String>(&snap, &log, &NOTES, vaultfile::PRIVATE)?;
//! assert_eq!(opened.entries, ["one", "two"]);
//! opened.journal.fold(&["two".to_owned()])?;
//! drop(opened);
//!
//! let opened = journal::open::<String>(&snap, &log, &NOTES, vaultfile::PRIVATE)?;
//! assert_eq!(opened.entries, ["two"]);
//! assert_eq!(opened.logged, 0);
//! # Ok(())
//! # }
//! ```

use std::{
    fmt,
    path::{Path, PathBuf},
};

use serde::{Serialize, de::DeserializeOwned};

use crate::{Error, Store, log, snapshot};

/// [`Journal::should_fold`] leaves a log shorter than this alone, however
/// small the snapshot.
pub const FOLD_AT_LEAST: u64 = 1 << 20;

/// The two files of one journal, and an appender for its log.
pub struct Journal<T> {
    snapshot: PathBuf,
    log: PathBuf,
    store: Store,
    mode: u32,
    /// Length of the snapshot as last read or written.
    snapshot_len: u64,
    /// `None` when the log could not be used: unreadable, or poisoned by a
    /// failed append. The next [`Journal::fold`] starts it over.
    appender: Option<log::Appender<T>>,
}

impl<T> fmt::Debug for Journal<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Journal")
            .field("snapshot", &self.snapshot)
            .field("log", &self.log)
            .field("snapshot_len", &self.snapshot_len)
            .field("appender", &self.appender)
            .finish_non_exhaustive()
    }
}

/// A journal read by [`open`].
#[derive(Debug)]
pub struct Opened<T> {
    /// Appends to the log and folds.
    pub journal: Journal<T>,
    /// The snapshot's entries, then the log's, in the order written.
    pub entries: Vec<T>,
    /// How many of [`entries`](Self::entries) came from the log.
    pub logged: usize,
    /// Files that were ignored as unreadable (not of this store or version,
    /// damaged), and why. Their entries are lost; callers may want to log
    /// this.
    pub ignored: Vec<(PathBuf, Error)>,
    /// Why reading the log stopped; anything but [`log::Tail::Clean`] means
    /// it was cut back to its last good frame.
    pub tail: log::Tail,
}

/// Opens the journal made of the snapshot at `snapshot` and the log at
/// `log`, creating an empty log with permissions `mode` if there is none.
///
/// A snapshot or log that can't be decoded is ignored and listed in
/// [`Opened::ignored`]; a log ignored that way is replaced by the next
/// [`Journal::fold`]. The caller must be the only writer of both files.
///
/// # Errors
///
/// [`Error::Io`] only.
pub fn open<T: Serialize + DeserializeOwned>(
    snapshot: impl AsRef<Path>,
    log: impl AsRef<Path>,
    store: &Store,
    mode: u32,
) -> Result<Opened<T>, Error> {
    let (snapshot, log) = (snapshot.as_ref(), log.as_ref());
    let mut ignored = Vec::new();
    let mut entries = match snapshot::read::<Vec<T>>(snapshot, store) {
        Ok(entries) => entries.unwrap_or_default(),
        Err(Error::Io(e)) => return Err(Error::Io(e)),
        Err(why) => {
            ignored.push((snapshot.to_owned(), why));
            Vec::new()
        }
    };
    let snapshot_len = match std::fs::metadata(snapshot) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(Error::Io(e)),
    };
    let (logged, tail, appender) = match log::open::<T>(log, store, mode) {
        Ok(opened) => {
            let logged = opened.entries.len();
            entries.extend(opened.entries);
            (logged, opened.tail, Some(opened.appender))
        }
        Err(Error::Io(e)) => return Err(Error::Io(e)),
        Err(why) => {
            ignored.push((log.to_owned(), why));
            (0, log::Tail::Clean, None)
        }
    };
    Ok(Opened {
        journal: Journal {
            snapshot: snapshot.to_owned(),
            log: log.to_owned(),
            store: *store,
            mode,
            snapshot_len,
            appender,
        },
        entries,
        logged,
        ignored,
        tail,
    })
}

impl<T: Serialize> Journal<T> {
    /// Appends `values` to the log with one write and sync (see
    /// [`log::Appender::push_all`]). Returns how many were written.
    ///
    /// # Errors
    ///
    /// As [`log::Appender::push_all`], and [`Error::Poisoned`] while the log
    /// is unusable (until the next [`fold`](Self::fold)).
    pub fn append<'v>(&mut self, values: impl IntoIterator<Item = &'v T>) -> Result<usize, Error>
    where
        T: 'v,
    {
        let appender = self.appender.as_mut().ok_or(Error::Poisoned)?;
        let pushed = appender.push_all(values);
        if matches!(pushed, Err(Error::Poisoned)) {
            self.appender = None;
        }
        pushed
    }

    /// Replaces the snapshot with `all` and empties the log. Returns the new
    /// snapshot's length.
    ///
    /// # Errors
    ///
    /// [`Error::Encode`] or [`Error::Io`]. If the snapshot was written but
    /// the log could not be emptied, the log is unusable until a fold
    /// succeeds.
    pub fn fold(&mut self, all: &[T]) -> Result<usize, Error> {
        let written = snapshot::write(&self.snapshot, &self.store, all, self.mode)?;
        self.snapshot_len = u64::try_from(written).unwrap_or(u64::MAX);
        self.appender = None;
        self.appender = Some(log::rewrite(&self.log, &self.store, self.mode, [])?);
        Ok(written)
    }

    /// The log's length in bytes, header included; 0 while it is unusable.
    pub fn log_len(&self) -> u64 {
        self.appender.as_ref().map_or(0, log::Appender::len)
    }

    /// Whether it is time to [`fold`](Self::fold): the log is unusable, or
    /// longer than both the snapshot and [`FOLD_AT_LEAST`]. Folding then
    /// keeps the log at most about as large as the snapshot, and the cost
    /// of folding to about one snapshot write per snapshot's worth of
    /// appends.
    pub fn should_fold(&self) -> bool {
        self.appender.is_none() || self.log_len() > self.snapshot_len.max(FOLD_AT_LEAST)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Store = Store::new(*b"JOURNAL\0", 1);

    fn paths(dir: &Path) -> (PathBuf, PathBuf) {
        (dir.join("j.bin"), dir.join("j.log"))
    }

    fn open_u32(dir: &Path) -> Opened<u32> {
        let (s, l) = paths(dir);
        open(s, l, &S, crate::PRIVATE).unwrap()
    }

    #[test]
    fn appends_survive_and_a_fold_moves_them_into_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let mut o = open_u32(dir.path());
        assert_eq!((o.entries.len(), o.logged, o.ignored.len()), (0, 0, 0));
        assert_eq!(o.journal.append(&[1, 2]).unwrap(), 2);
        drop(o);
        let mut o = open_u32(dir.path());
        assert_eq!((o.entries.clone(), o.logged), (vec![1, 2], 2));
        o.journal.fold(&[2]).unwrap();
        o.journal.append(&[3]).unwrap();
        drop(o);
        let o = open_u32(dir.path());
        assert_eq!((o.entries, o.logged), (vec![2, 3], 1));
    }

    #[test]
    fn unreadable_files_are_ignored_and_a_fold_starts_the_log_over() {
        let dir = tempfile::tempdir().unwrap();
        let (s, l) = paths(dir.path());
        std::fs::write(&s, b"not a snapshot").unwrap();
        std::fs::write(&l, b"not a log either").unwrap();
        let mut o = open_u32(dir.path());
        assert!(o.entries.is_empty());
        assert_eq!(o.ignored.len(), 2);
        assert!(o.journal.should_fold());
        assert!(matches!(o.journal.append(&[1]), Err(Error::Poisoned)));
        o.journal.fold(&[7]).unwrap();
        assert!(!o.journal.should_fold());
        o.journal.append(&[8]).unwrap();
        drop(o);
        let o = open_u32(dir.path());
        assert_eq!((o.entries, o.ignored.len()), (vec![7, 8], 0));
    }

    #[test]
    fn should_fold_once_the_log_outgrows_the_snapshot_and_the_floor() {
        let dir = tempfile::tempdir().unwrap();
        let (s, l) = paths(dir.path());
        let mut j = open::<Vec<u8>>(&s, &l, &S, crate::PRIVATE).unwrap().journal;
        let chunk = vec![vec![0u8; 64 << 10]];
        while j.log_len() <= FOLD_AT_LEAST {
            assert!(!j.should_fold());
            j.append(&chunk).unwrap();
        }
        assert!(j.should_fold());
        // A snapshot larger than the log puts the threshold at its size.
        j.fold(&[vec![0u8; 3 << 20]]).unwrap();
        while j.log_len() <= 3 << 20 {
            assert!(!j.should_fold());
            j.append(&chunk).unwrap();
        }
        assert!(j.should_fold());
    }
}
