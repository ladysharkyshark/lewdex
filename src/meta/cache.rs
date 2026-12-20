//! The metadata store: one [`vaultfile::snapshot`], `CACHE_DIR/meta.bin`,
//! with a record for every media file the library holds: its path, when it
//! was first seen (Unix ns) and its [`MetaState`] with the stamp it is for.
//!
//! A record knows when the file was first seen (`added`, never written to the
//! file itself) and what the metadata pass made of it, for one version of the
//! file (`stamp`). It is only ever filled by the background pass
//! ([`super::worker`]) and by edits ([`MetaCache::put`]); nothing here reads a
//! media file.
//!
//! The document is loaded once at startup, before the first pass, so date
//! added is known straight away. Changes are kept in memory and written out
//! by [`MetaCache::flush`] (atomically, see [`vaultfile::write_atomic`]), which the
//! worker calls every few seconds while busy and at the end of every pass.
//! Losing the last few seconds in a crash costs nothing but a re-read: date
//! added is seeded from the file's birth time, so it comes back the same.

use parking_lot::Mutex;
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};
use vaultfile::{Store, snapshot};

use crate::{
    clock::{Clock, from_unix_ns, unix_ns},
    flushed::Flushed,
};

use super::model::{Snapshot, Stamp};

/// Bump the version whenever `Snapshot`, a schema or the records change
/// meaning; an older store is then dropped and rebuilt by the next pass.
const STORE: Store = Store::new(*b"PVMETA\0\0", 6);

/// Name of the store inside `CACHE_DIR`.
pub const FILE_NAME: &str = "meta.bin";

/// What the metadata pass knows about one file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum MetaState {
    /// Not read yet (or the file changed since).
    Pending,
    Ready(Arc<Snapshot>),
    /// Reading failed; the message says why. Retried when the file changes
    /// or a scan is triggered by hand.
    Unreadable(Arc<str>),
    /// No metadata backend for this file type.
    Unsupported,
}

impl MetaState {
    /// Same state, comparing snapshots by pointer first.
    pub fn same(&self, other: &MetaState) -> bool {
        match (self, other) {
            (MetaState::Ready(a), MetaState::Ready(b)) => Arc::ptr_eq(a, b) || a == b,
            _ => self == other,
        }
    }

    pub fn snapshot(&self) -> Option<&Arc<Snapshot>> {
        match self {
            MetaState::Ready(s) => Some(s),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    /// The version of the file `state` describes; `None` while pending.
    pub stamp: Option<Stamp>,
    /// First seen: the file's birth time (else mtime) when the library first
    /// saw it under this path. Carried over by edits.
    pub added: SystemTime,
    pub state: MetaState,
}

/// One record on disk: path, stamp, date added in Unix ns, state.
type DiskRecord = (String, Option<Stamp>, i64, MetaState);

fn from_disk((rel, stamp, added, state): DiskRecord) -> (String, Record) {
    // A pending record has no stamp, and a record without one is pending.
    let (stamp, state) = match (stamp, state) {
        (Some(_), MetaState::Pending) | (None, _) => (None, MetaState::Pending),
        (stamp, state) => (stamp, state),
    };
    let added = from_unix_ns(added);
    (
        rel,
        Record {
            stamp,
            added,
            state,
        },
    )
}

pub struct MetaCache {
    path: PathBuf,
    clock: Arc<dyn Clock>,
    /// Its generation moves on every change; readers can tell whether they
    /// are behind.
    records: Flushed<HashMap<String, Record>>,
    /// Told the relative path of every record that changed or went away.
    subscribers: Mutex<Vec<mpsc::Sender<String>>>,
}

impl std::fmt::Debug for MetaCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetaCache")
            .field("path", &self.path)
            .field("records", &self.len())
            .field("generation", &self.generation())
            .finish_non_exhaustive()
    }
}

impl MetaCache {
    /// Loads `path` if it holds a current document; anything else (missing,
    /// unparsable, an older version) starts empty and is replaced on the
    /// next flush.
    pub fn open(path: PathBuf, clock: Arc<dyn Clock>) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let records = match snapshot::read::<Vec<DiskRecord>>(&path, &STORE) {
            Ok(Some(records)) => records.into_iter().map(from_disk).collect(),
            Ok(None) => HashMap::new(),
            Err(vaultfile::Error::Io(e)) => return Err(e),
            Err(why) => {
                tracing::info!(path = %path.display(), %why, "metadata store is old or unreadable; rebuilding");
                HashMap::new()
            }
        };
        tracing::info!(records = records.len(), "metadata store loaded");
        Ok(Self {
            path,
            clock,
            records: Flushed::new(records),
            subscribers: Mutex::default(),
        })
    }

    pub fn clock(&self) -> &dyn Clock {
        &*self.clock
    }

    pub fn len(&self) -> usize {
        self.records.read().len()
    }

    pub fn generation(&self) -> u64 {
        self.records.generation()
    }

    #[cfg(test)]
    pub fn is_dirty(&self) -> bool {
        self.records.is_dirty()
    }

    /// The record for `rel`, if the pass has seen it.
    pub fn get(&self, rel: &str) -> Option<Record> {
        self.records.read().get(rel).cloned()
    }

    /// Date added, if known.
    pub fn added(&self, rel: &str) -> Option<SystemTime> {
        self.records.read().get(rel).map(|r| r.added)
    }

    /// Records the outcome of an edit: the file at `rel` is now `stamp` and
    /// says `snapshot`. Date added is carried over (an edit replaces the
    /// inode, so the new file's birth time would say "now").
    pub fn put(&self, rel: &str, stamp: Stamp, snapshot: Arc<Snapshot>) {
        self.update(rel, |old| Record {
            stamp: Some(stamp),
            added: old.map_or_else(|| self.clock.now(), |r| r.added),
            state: MetaState::Ready(snapshot),
        });
    }

    /// Replaces the record for `rel` with whatever `f` makes of the old one.
    pub fn update(&self, rel: &str, f: impl FnOnce(Option<&Record>) -> Record) {
        let mut records = self.records.write();
        let new = f(records.get(rel));
        if records.get(rel) == Some(&new) {
            return;
        }
        records.insert(rel.to_owned(), new);
        drop(records);
        self.changed(rel);
    }

    /// Like [`Self::update`], but only if `still_valid()` holds while no one
    /// else can change the record; returns whether it was applied. The worker
    /// uses this to make sure an edit that lands while it was reading the old
    /// file is never overwritten by that stale read.
    pub fn update_if(
        &self,
        rel: &str,
        still_valid: impl FnOnce(Option<&Record>) -> bool,
        f: impl FnOnce(Option<&Record>) -> Record,
    ) -> bool {
        let mut records = self.records.write();
        if !still_valid(records.get(rel)) {
            return false;
        }
        let new = f(records.get(rel));
        if records.get(rel) != Some(&new) {
            records.insert(rel.to_owned(), new);
            drop(records);
            self.changed(rel);
        }
        true
    }

    pub fn remove(&self, rel: &str) {
        if self.records.write().remove(rel).is_some() {
            self.changed(rel);
        }
    }

    /// Drops every record for which `keep` is false; returns how many went.
    pub fn retain(&self, mut keep: impl FnMut(&str) -> bool) -> usize {
        let mut gone = Vec::new();
        self.records.write().retain(|rel, _| {
            let k = keep(rel);
            if !k {
                gone.push(rel.clone());
            }
            k
        });
        for rel in &gone {
            self.changed(rel);
        }
        gone.len()
    }

    /// A receiver told the path of every record that changes or goes away
    /// from now on (edits included), for derived structures such as the
    /// search index.
    pub fn subscribe(&self) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel();
        self.subscribers.lock().push(tx);
        rx
    }

    fn changed(&self, rel: &str) {
        self.records.changed();
        self.subscribers
            .lock()
            .retain(|tx| tx.send(rel.to_owned()).is_ok());
    }

    /// Writes the store if anything changed since the last flush, and
    /// says how many bytes it wrote (`None`: nothing to write).
    /// Blocking: a full serialisation and an `fsync`.
    pub fn flush(&self) -> io::Result<Option<usize>> {
        // Copy out under the lock (cheap: snapshots are shared), serialise
        // outside it so the worker and edits are never held up.
        self.records.flush(
            |records| {
                let mut out: Vec<DiskRecord> = records
                    .iter()
                    .map(|(rel, r)| (rel.clone(), r.stamp, unix_ns(r.added), r.state.clone()))
                    .collect();
                out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                out
            },
            |records| {
                Ok(snapshot::write(
                    &self.path,
                    &STORE,
                    &records,
                    vaultfile::PRIVATE,
                )?)
            },
        )
    }
}

pub fn stamp_of(path: &Path) -> Result<Stamp, super::MetaError> {
    let meta = fs::metadata(path)?;
    Stamp::of(&meta)
        .ok_or_else(|| super::MetaError::Io(io::Error::other("file has no usable mtime")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::model::Metadata;

    use crate::clock::from_unix_secs as at;

    fn open(dir: &Path) -> MetaCache {
        MetaCache::open(
            dir.join(FILE_NAME),
            Arc::new(crate::clock::ManualClock::at_secs(1000)),
        )
        .unwrap()
    }

    fn snap(title: &str) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            metadata: Metadata {
                title: Some(title.into()),
                ..Metadata::default()
            },
            ..Snapshot::default()
        })
    }

    fn stamp(n: i64) -> Stamp {
        Stamp {
            mtime_ns: n,
            size: 10,
        }
    }

    #[test]
    fn every_state_survives_a_round_trip() {
        let dir = crate::testutil::scratch();
        let cache = open(dir.path());
        let records = [
            ("pro/a.mp4", Some(stamp(1)), MetaState::Ready(snap("A"))),
            (
                "pro/b.mp4",
                Some(stamp(2)),
                MetaState::Unreadable("bad".into()),
            ),
            ("pro/c.webm", Some(stamp(3)), MetaState::Unsupported),
            ("pro/d.mp4", None, MetaState::Pending),
        ];
        for (i, (rel, stamp, state)) in records.iter().enumerate() {
            cache.update(rel, |_| Record {
                stamp: *stamp,
                added: at(i as u64),
                state: state.clone(),
            });
        }
        cache.flush().unwrap();
        assert!(!cache.is_dirty());
        let again = open(dir.path());
        assert_eq!(again.len(), 4);
        for (i, (rel, stamp, state)) in records.iter().enumerate() {
            let r = again.get(rel).unwrap();
            assert_eq!((r.stamp, r.added, &r.state), (*stamp, at(i as u64), state));
        }
        let leftovers: Vec<_> = fs::read_dir(dir.path()).unwrap().flatten().collect();
        assert_eq!(leftovers.len(), 1, "no temp files left behind");
    }

    #[test]
    fn put_carries_date_added_over_and_seeds_from_the_clock() {
        let dir = crate::testutil::scratch();
        let cache = open(dir.path());
        cache.update("pro/a.mp4", |_| Record {
            stamp: Some(stamp(1)),
            added: at(5),
            state: MetaState::Ready(snap("old")),
        });
        cache.put("pro/a.mp4", stamp(2), snap("new"));
        let r = cache.get("pro/a.mp4").unwrap();
        assert_eq!(r.added, at(5));
        assert_eq!(r.stamp, Some(stamp(2)));
        assert!(
            matches!(&r.state, MetaState::Ready(s) if s.metadata.title.as_deref() == Some("new"))
        );

        cache.put("pro/new.mp4", stamp(1), snap("x"));
        assert_eq!(cache.added("pro/new.mp4"), Some(at(1000)));
    }

    #[test]
    fn other_versions_and_garbage_start_empty() {
        let dir = crate::testutil::scratch();
        let p = dir.path().join(FILE_NAME);
        let older: Vec<DiskRecord> = vec![("pro/a.mp4".into(), None, 0, MetaState::Pending)];
        snapshot::write(
            &p,
            &Store::new(*b"PVMETA\0\0", 4),
            &older,
            vaultfile::PRIVATE,
        )
        .unwrap();
        assert_eq!(open(dir.path()).len(), 0);
        fs::write(&p, br#"{"version":5,"entries":{}}"#).unwrap();
        let cache = open(dir.path());
        assert_eq!(cache.len(), 0);
        cache.put("pro/a.mp4", stamp(1), snap("A"));
        cache.flush().unwrap();
        assert_eq!(open(dir.path()).len(), 1);
    }

    #[test]
    fn flush_only_writes_when_something_changed() {
        let dir = crate::testutil::scratch();
        let cache = open(dir.path());
        cache.flush().unwrap();
        assert!(!dir.path().join(FILE_NAME).exists());
        cache.put("pro/a.mp4", stamp(1), snap("A"));
        let g = cache.generation();
        // Writing the same record again is not a change.
        cache.put(
            "pro/a.mp4",
            stamp(1),
            Arc::clone(
                &cache
                    .get("pro/a.mp4")
                    .map(|r| match r.state {
                        MetaState::Ready(s) => s,
                        _ => unreachable!(),
                    })
                    .unwrap(),
            ),
        );
        assert_eq!(cache.generation(), g);
        cache.flush().unwrap();
        assert!(dir.path().join(FILE_NAME).exists());
    }

    #[test]
    fn update_if_refuses_when_the_check_fails() {
        let dir = crate::testutil::scratch();
        let cache = open(dir.path());
        cache.put("pro/a.mp4", stamp(2), snap("edited"));
        let applied = cache.update_if("pro/a.mp4", |_| false, |_| unreachable!());
        assert!(!applied);
        assert_eq!(cache.get("pro/a.mp4").unwrap().stamp, Some(stamp(2)));
    }

    #[test]
    fn subscribers_hear_about_changes_and_removals() {
        let dir = crate::testutil::scratch();
        let cache = open(dir.path());
        let rx = cache.subscribe();
        cache.put("pro/a.mp4", stamp(1), snap("A"));
        cache.put("pro/b.mp4", stamp(1), snap("B"));
        cache.remove("pro/a.mp4");
        assert_eq!(cache.retain(|rel| rel != "pro/b.mp4"), 1);
        let got: Vec<String> = rx.try_iter().collect();
        assert_eq!(got, ["pro/a.mp4", "pro/b.mp4", "pro/a.mp4", "pro/b.mp4"]);
        drop(rx);
        cache.put("pro/c.mp4", stamp(1), snap("C")); // a dropped receiver is forgotten
        assert!(cache.subscribers.lock().is_empty());
    }
}
