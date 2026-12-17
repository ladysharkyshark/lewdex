//! The metadata store: one JSON document, `CACHE_DIR/meta.json`, with a
//! record for every media file the library holds.
//!
//! ```text
//! { "version": 2,
//!   "entries": { "<rel>": { "stamp": {..} | null, "added": <ns>, "snapshot"?: {..}, "error"?: ".." } } }
//! ```
//!
//! A record knows when the file was first seen (`added`, never written to the
//! file itself) and what the metadata pass made of it, for one version of the
//! file (`stamp`). It is only ever filled by the background pass
//! ([`super::worker`]) and by edits ([`MetaCache::put`]); nothing here reads a
//! media file.
//!
//! The document is loaded once at startup, before the first pass, so date
//! added is known straight away. Changes are kept in memory and written out
//! by [`MetaCache::flush`] (temp file, `fsync`, atomic rename), which the
//! worker calls every few seconds while busy and at the end of every pass.
//! Losing the last few seconds in a crash costs nothing but a re-read: date
//! added is seeded from the file's birth time, so it comes back the same.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};

use crate::clock::Clock;

use super::model::{Snapshot, Stamp};

/// Bump whenever `Snapshot`, a schema or this layout changes meaning; an
/// older document is then dropped and rebuilt by the next pass.
const VERSION: u32 = 2;

/// Name of the document inside `CACHE_DIR`.
pub const FILE_NAME: &str = "meta.json";

/// What the metadata pass knows about one file.
#[derive(Clone, Debug, PartialEq)]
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

#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    /// The version of the file `state` describes; `None` while pending.
    pub stamp: Option<Stamp>,
    /// First seen: the file's birth time (else mtime) when the library first
    /// saw it under this path. Carried over by edits.
    pub added: SystemTime,
    pub state: MetaState,
}

impl Record {
    /// The snapshot, if it describes the file as it is at `current`.
    pub fn ready_at(&self, current: Stamp) -> Option<&Arc<Snapshot>> {
        match &self.state {
            MetaState::Ready(s) if self.stamp == Some(current) => Some(s),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Document {
    version: u32,
    entries: BTreeMap<String, DiskRecord>,
}

#[derive(Serialize, Deserialize)]
struct DiskRecord {
    stamp: Option<Stamp>,
    /// Nanoseconds since the Unix epoch (negative before it).
    added: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot: Option<Arc<Snapshot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unsupported: bool,
}

impl DiskRecord {
    fn of(r: &Record) -> DiskRecord {
        let mut d = DiskRecord {
            stamp: r.stamp,
            added: to_ns(r.added),
            snapshot: None,
            error: None,
            unsupported: false,
        };
        match &r.state {
            MetaState::Pending => d.stamp = None,
            MetaState::Ready(s) => d.snapshot = Some(Arc::clone(s)),
            MetaState::Unreadable(e) => d.error = Some(Arc::clone(e)),
            MetaState::Unsupported => d.unsupported = true,
        }
        d
    }

    fn into_record(self) -> Record {
        let state = match (self.snapshot, self.error, self.unsupported) {
            _ if self.stamp.is_none() => MetaState::Pending,
            (Some(s), _, _) => MetaState::Ready(s),
            (None, Some(e), _) => MetaState::Unreadable(e),
            (None, None, true) => MetaState::Unsupported,
            (None, None, false) => MetaState::Pending,
        };
        Record {
            stamp: if state == MetaState::Pending {
                None
            } else {
                self.stamp
            },
            added: from_ns(self.added),
            state,
        }
    }
}

pub fn to_ns(t: SystemTime) -> i64 {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(e) => i64::try_from(e.duration().as_nanos()).map_or(i64::MIN, |n| -n),
    }
}

pub fn from_ns(ns: i64) -> SystemTime {
    let d = Duration::from_nanos(ns.unsigned_abs());
    if ns >= 0 {
        SystemTime::UNIX_EPOCH + d
    } else {
        SystemTime::UNIX_EPOCH - d
    }
}

pub struct MetaCache {
    path: PathBuf,
    clock: Arc<dyn Clock>,
    records: RwLock<HashMap<String, Record>>,
    dirty: AtomicBool,
    /// Serialises writers of the document.
    flushing: Mutex<()>,
    /// Bumped on every change; readers can tell whether they are behind.
    generation: AtomicU64,
    /// Told the relative path of every record that changed or went away.
    subscribers: Mutex<Vec<mpsc::Sender<String>>>,
}

impl std::fmt::Debug for MetaCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetaCache")
            .field("path", &self.path)
            .field("records", &self.len())
            .field("dirty", &self.dirty.load(Ordering::Relaxed))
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
        let records = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Document>(&bytes) {
                Ok(doc) if doc.version == VERSION => doc
                    .entries
                    .into_iter()
                    .map(|(rel, d)| (rel, d.into_record()))
                    .collect(),
                Ok(doc) => {
                    tracing::info!(
                        found = doc.version,
                        want = VERSION,
                        "metadata store is from another version; rebuilding"
                    );
                    HashMap::new()
                }
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "metadata store is unreadable; rebuilding");
                    HashMap::new()
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => HashMap::new(),
            Err(e) => return Err(e),
        };
        tracing::info!(records = records.len(), "metadata store loaded");
        Ok(Self {
            path,
            clock,
            records: RwLock::new(records),
            dirty: AtomicBool::new(false),
            flushing: Mutex::new(()),
            generation: AtomicU64::new(0),
            subscribers: Mutex::default(),
        })
    }

    pub fn clock(&self) -> &dyn Clock {
        &*self.clock
    }

    pub fn len(&self) -> usize {
        self.read().len()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    /// The record for `rel`, if the pass has seen it.
    pub fn get(&self, rel: &str) -> Option<Record> {
        self.read().get(rel).cloned()
    }

    /// Date added, if known.
    pub fn added(&self, rel: &str) -> Option<SystemTime> {
        self.read().get(rel).map(|r| r.added)
    }

    /// Every relative path with a record.
    pub fn rels(&self) -> Vec<String> {
        self.read().keys().cloned().collect()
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
        let mut records = self.write();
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
        still_valid: impl FnOnce() -> bool,
        f: impl FnOnce(Option<&Record>) -> Record,
    ) -> bool {
        let mut records = self.write();
        if !still_valid() {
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
        if self.write().remove(rel).is_some() {
            self.changed(rel);
        }
    }

    /// Drops every record for which `keep` is false; returns how many went.
    pub fn retain(&self, mut keep: impl FnMut(&str) -> bool) -> usize {
        let mut gone = Vec::new();
        self.write().retain(|rel, _| {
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
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx);
        rx
    }

    fn changed(&self, rel: &str) {
        self.dirty.store(true, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|tx| tx.send(rel.to_owned()).is_ok());
    }

    /// Writes the document if anything changed since the last flush.
    /// Blocking: a full serialisation and an `fsync`.
    pub fn flush(&self) -> io::Result<()> {
        let _one_at_a_time = self.flushing.lock().unwrap_or_else(|e| e.into_inner());
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        // Copy out under the lock (cheap: snapshots are shared), serialise
        // outside it so the worker and edits are never held up.
        let entries: BTreeMap<String, DiskRecord> = self
            .read()
            .iter()
            .map(|(rel, r)| (rel.clone(), DiskRecord::of(r)))
            .collect();
        let result = serde_json::to_vec(&Document {
            version: VERSION,
            entries,
        })
        .map_err(io::Error::other)
        .and_then(|json| write_atomic(&self.path, &json));
        if result.is_err() {
            // Try again next time.
            self.dirty.store(true, Ordering::Release);
        }
        result
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, HashMap<String, Record>> {
        self.records.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<String, Record>> {
        self.records.write().unwrap_or_else(|e| e.into_inner())
    }
}

/// Temp file in the same directory, `fsync`, rename over `dst`, `fsync` the
/// directory: readers see the old document or the new one, never a mix.
fn write_atomic(dst: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = dst.with_extension(format!("json.{}.tmp", std::process::id()));
    let result = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, dst)?;
        if let Some(dir) = dst.parent()
            && let Ok(d) = fs::File::open(dir)
        {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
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

    struct Fixed(SystemTime);
    impl Clock for Fixed {
        fn now(&self) -> SystemTime {
            self.0
        }
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn open(dir: &Path) -> MetaCache {
        MetaCache::open(dir.join(FILE_NAME), Arc::new(Fixed(at(1000)))).unwrap()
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
        let dir = tempfile::tempdir().unwrap();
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
        // Readable for debugging: one document, plain JSON.
        let text = fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(text.starts_with("{\"version\":2,"), "{text}");
        let leftovers: Vec<_> = fs::read_dir(dir.path()).unwrap().flatten().collect();
        assert_eq!(leftovers.len(), 1, "no temp files left behind");
    }

    #[test]
    fn put_carries_date_added_over_and_seeds_from_the_clock() {
        let dir = tempfile::tempdir().unwrap();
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
        assert_eq!(
            r.ready_at(stamp(2)).unwrap().metadata.title.as_deref(),
            Some("new")
        );
        assert!(r.ready_at(stamp(1)).is_none(), "stale stamps are not ready");

        cache.put("pro/new.mp4", stamp(1), snap("x"));
        assert_eq!(cache.added("pro/new.mp4"), Some(at(1000)));
    }

    #[test]
    fn other_versions_and_garbage_start_empty() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(FILE_NAME);
        fs::write(&p, br#"{"version":1,"entries":{}}"#).unwrap();
        assert_eq!(open(dir.path()).len(), 0);
        fs::write(&p, b"{not json").unwrap();
        let cache = open(dir.path());
        assert_eq!(cache.len(), 0);
        cache.put("pro/a.mp4", stamp(1), snap("A"));
        cache.flush().unwrap();
        assert_eq!(open(dir.path()).len(), 1);
    }

    #[test]
    fn flush_only_writes_when_something_changed() {
        let dir = tempfile::tempdir().unwrap();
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
        let dir = tempfile::tempdir().unwrap();
        let cache = open(dir.path());
        cache.put("pro/a.mp4", stamp(2), snap("edited"));
        let applied = cache.update_if("pro/a.mp4", || false, |_| unreachable!());
        assert!(!applied);
        assert_eq!(cache.get("pro/a.mp4").unwrap().stamp, Some(stamp(2)));
    }

    #[test]
    fn subscribers_hear_about_changes_and_removals() {
        let dir = tempfile::tempdir().unwrap();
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
        assert!(cache.subscribers.lock().unwrap().is_empty());
    }

    #[test]
    fn times_before_the_epoch_round_trip() {
        for t in [
            at(0),
            at(1_700_000_000),
            SystemTime::UNIX_EPOCH - Duration::from_secs(86_400),
        ] {
            assert_eq!(from_ns(to_ns(t)), t);
        }
    }
}
