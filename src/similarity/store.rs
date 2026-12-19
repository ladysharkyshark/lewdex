//! The feature store: one mediasig [`Signature`] per content ID, and the IDs
//! whose extraction failed lately.
//!
//! On disk it is two [vaultfile] files in `CACHE_DIR`:
//!
//! * `features.bin`, a snapshot of every [`Entry`], written only at startup;
//! * `features.log`, a log that every new signature or failure is appended
//!   to while the server runs (one frame, about 190 bytes, per file).
//!
//! [`FeatureStore::open`] reads the snapshot, then the log on top of it
//! (later entries win). If the log held anything, it folds both into a new
//! snapshot, leaving out IDs no library file has any more and failures older
//! than [`FAILURE_MEMORY`], and empties the log. So the large file is
//! written once per start, never while the pass runs. A crash between the
//! two writes only means the log is applied a second time next start, which
//! changes nothing.
//!
//! Everything here can be computed again from the media, so a file that is
//! missing, damaged, or from another version ([`STORE`]) is ignored with a
//! warning.
//!
//! The recommender reads signatures through [`SignatureSource`]: one
//! immutable [`SignatureSet`] per kind, rebuilt on first use after
//! [`FeatureStore::publish`].

use std::{
    collections::HashMap,
    fmt, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use mediasig::{Index, SIGNATURE_LEN, Signature};
use serde::{Deserialize, Serialize};
use vaultfile::{Store, log, snapshot};

use crate::{
    library::Kind,
    mediaid::MediaId,
    recommend::source::{SignatureSet, SignatureSource},
};

/// Snapshot file in `CACHE_DIR`.
pub const SNAPSHOT_FILE: &str = "features.bin";
/// Log file in `CACHE_DIR`.
pub const LOG_FILE: &str = "features.log";

/// Bump when what is extracted changes (sampling, scaling, which streams);
/// mediasig's own [`LAYOUT_VERSION`](mediasig::LAYOUT_VERSION) is part of the
/// version too.
const EXTRACT_VERSION: u32 = 1;
/// The store's magic and version, for both files.
pub const STORE: Store = Store::new(
    *b"PVFEATS\0",
    (EXTRACT_VERSION << 16) | mediasig::LAYOUT_VERSION as u32,
);

/// How long a failed extraction is remembered before the file is tried again.
pub const FAILURE_MEMORY: Duration = Duration::from_secs(24 * 60 * 60);

/// Whether a content ID belongs to a file in the library now.
pub type Live = Arc<dyn Fn(MediaId) -> bool + Send + Sync>;

/// One record of either file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Entry {
    Signature {
        id: [u8; 16],
        kind: StoredKind,
        sig: SigBytes,
    },
    Failed {
        id: [u8; 16],
        /// Seconds since the Unix epoch.
        at: u64,
    },
}

/// [`Kind`] as stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StoredKind {
    Photo,
    Video,
}

impl From<Kind> for StoredKind {
    fn from(k: Kind) -> Self {
        match k {
            Kind::Photo => StoredKind::Photo,
            Kind::Video => StoredKind::Video,
        }
    }
}

impl From<StoredKind> for Kind {
    fn from(k: StoredKind) -> Self {
        match k {
            StoredKind::Photo => Kind::Photo,
            StoredKind::Video => Kind::Video,
        }
    }
}

/// A signature's bytes, stored as one postcard byte string (serde has no
/// impls for arrays this long).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SigBytes(pub [u8; SIGNATURE_LEN]);

impl fmt::Debug for SigBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Signature::from_bytes(self.0).fmt(f)
    }
}

impl Serialize for SigBytes {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(&self.0)
    }
}

impl<'de> Deserialize<'de> for SigBytes {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = SigBytes;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{SIGNATURE_LEN} bytes")
            }
            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<SigBytes, E> {
                <[u8; SIGNATURE_LEN]>::try_from(v)
                    .map(SigBytes)
                    .map_err(|_| E::invalid_length(v.len(), &self))
            }
        }
        d.deserialize_bytes(V)
    }
}

#[derive(Default)]
struct Records {
    sigs: HashMap<MediaId, (Kind, Signature)>,
    /// When each ID last failed.
    failed: HashMap<MediaId, SystemTime>,
}

impl Records {
    fn apply(&mut self, entry: Entry) {
        match entry {
            Entry::Signature { id, kind, sig } => {
                let id = MediaId(id);
                self.failed.remove(&id);
                self.sigs
                    .insert(id, (kind.into(), Signature::from_bytes(sig.0)));
            }
            Entry::Failed { id, at } => {
                let id = MediaId(id);
                self.sigs.remove(&id);
                self.failed
                    .insert(id, SystemTime::UNIX_EPOCH + Duration::from_secs(at));
            }
        }
    }

    /// Every record, sorted by ID so the snapshot is reproducible.
    fn entries(&self) -> Vec<Entry> {
        let mut out: Vec<Entry> = self
            .sigs
            .iter()
            .map(|(id, (kind, sig))| Entry::Signature {
                id: id.0,
                kind: (*kind).into(),
                sig: SigBytes(*sig.as_bytes()),
            })
            .chain(self.failed.iter().map(|(id, at)| Entry::Failed {
                id: id.0,
                at: secs(*at),
            }))
            .collect();
        out.sort_by_key(|e| match e {
            Entry::Signature { id, .. } | Entry::Failed { id, .. } => *id,
        });
        out
    }
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

struct Inner {
    records: Records,
    /// `None` after an append failed beyond repair: the store then keeps
    /// working in memory and the next start recomputes what was lost.
    log: Option<log::Appender<Entry>>,
}

#[derive(Default)]
struct Slabs {
    /// The generation these were built for.
    built: u64,
    photo: Option<Option<Arc<SignatureSet>>>,
    video: Option<Option<Arc<SignatureSet>>>,
}

pub struct FeatureStore {
    dir: PathBuf,
    inner: Mutex<Inner>,
    live: Live,
    /// Bumped by [`FeatureStore::publish`] when anything changed.
    generation: AtomicU64,
    /// Bumped by every change; `publish` compares it with `published`.
    changes: AtomicU64,
    published: AtomicU64,
    slabs: Mutex<Slabs>,
}

impl fmt::Debug for FeatureStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FeatureStore")
            .field("dir", &self.dir)
            .field("signatures", &self.len())
            .finish_non_exhaustive()
    }
}

impl FeatureStore {
    /// Loads the store from `cache_dir`, folding the log into the snapshot
    /// if it has entries (see the module docs). `live` says which IDs are in
    /// the library; when `prune` is false (the ID store is still empty, as
    /// after its own version bump) nothing is dropped for not being live.
    /// Blocking.
    pub fn open(cache_dir: &Path, live: Live, prune: bool, now: SystemTime) -> io::Result<Self> {
        std::fs::create_dir_all(cache_dir)?;
        let snap_path = cache_dir.join(SNAPSHOT_FILE);
        let log_path = cache_dir.join(LOG_FILE);
        let mut records = Records::default();
        match snapshot::read::<Vec<Entry>>(&snap_path, &STORE) {
            Ok(Some(entries)) => entries.into_iter().for_each(|e| records.apply(e)),
            Ok(None) => {}
            Err(vaultfile::Error::Io(e)) => return Err(e),
            Err(why) => tracing::warn!(
                path = %snap_path.display(), %why,
                "ignoring the feature store; signatures will be computed again"
            ),
        }
        let (logged, appender) = match log::open::<Entry>(&log_path, &STORE, vaultfile::PRIVATE) {
            Ok(opened) => {
                if opened.tail != log::Tail::Clean {
                    tracing::warn!(tail = ?opened.tail, "feature log had a damaged tail; cut back");
                }
                (opened.entries, Some(opened.appender))
            }
            Err(vaultfile::Error::Io(e)) => return Err(e),
            Err(why) => {
                tracing::warn!(path = %log_path.display(), %why, "ignoring the feature log");
                (Vec::new(), None)
            }
        };
        let fold = !logged.is_empty() || appender.is_none();
        logged.into_iter().for_each(|e| records.apply(e));
        let log = if fold {
            if prune {
                records.sigs.retain(|id, _| live(*id));
            }
            records
                .failed
                .retain(|_, at| now.duration_since(*at).unwrap_or_default() < FAILURE_MEMORY);
            let bytes = snapshot::write(&snap_path, &STORE, &records.entries(), vaultfile::PRIVATE)
                .map_err(into_io)?;
            tracing::info!(bytes, "feature log folded into the snapshot");
            Some(log::rewrite(&log_path, &STORE, vaultfile::PRIVATE, []).map_err(into_io)?)
        } else {
            appender
        };
        tracing::info!(signatures = records.sigs.len(), "feature store loaded");
        Ok(FeatureStore {
            dir: cache_dir.to_owned(),
            inner: Mutex::new(Inner { records, log }),
            live,
            generation: AtomicU64::new(1),
            changes: AtomicU64::new(0),
            published: AtomicU64::new(0),
            slabs: Mutex::new(Slabs::default()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many signatures are stored.
    pub fn len(&self) -> usize {
        self.lock().records.sigs.len()
    }

    /// Whether `id` has a signature.
    pub fn has(&self, id: MediaId) -> bool {
        self.lock().records.sigs.contains_key(&id)
    }

    /// The signature of `id`, if there is one.
    #[cfg(test)]
    pub fn get(&self, id: MediaId) -> Option<(Kind, Signature)> {
        self.lock().records.sigs.get(&id).copied()
    }

    /// Whether `id` failed less than [`FAILURE_MEMORY`] before `now`.
    pub fn failed_recently(&self, id: MediaId, now: SystemTime) -> bool {
        self.lock()
            .records
            .failed
            .get(&id)
            .is_some_and(|at| now.duration_since(*at).unwrap_or_default() < FAILURE_MEMORY)
    }

    /// How many IDs failed less than [`FAILURE_MEMORY`] before `now`.
    pub fn failures(&self, now: SystemTime) -> usize {
        self.lock()
            .records
            .failed
            .values()
            .filter(|at| now.duration_since(**at).unwrap_or_default() < FAILURE_MEMORY)
            .count()
    }

    /// Forgets every failure (in memory; the log keeps them until the next
    /// fold), so the next pass tries those files again.
    pub fn forget_failures(&self) {
        self.lock().records.failed.clear();
    }

    /// Stores the signature of `id` and appends it to the log. Blocking.
    pub fn put(&self, id: MediaId, kind: Kind, sig: Signature) {
        self.record(Entry::Signature {
            id: id.0,
            kind: kind.into(),
            sig: SigBytes(*sig.as_bytes()),
        });
    }

    /// Remembers that `id` could not be extracted at `at`. Blocking.
    pub fn fail(&self, id: MediaId, at: SystemTime) {
        self.record(Entry::Failed {
            id: id.0,
            at: secs(at),
        });
    }

    fn record(&self, entry: Entry) {
        let mut inner = self.lock();
        if let Some(appender) = inner.log.as_mut()
            && let Err(error) = appender.push(&entry)
        {
            tracing::warn!(%error, "cannot append to the feature log; keeping results in memory only");
            if matches!(error, vaultfile::Error::Poisoned) {
                inner.log = None;
            }
        }
        inner.records.apply(entry);
        drop(inner);
        self.changes.fetch_add(1, Ordering::Release);
    }

    /// Makes changes since the last call visible to [`SignatureSource`]
    /// readers: bumps the generation if anything changed. Cheap; the sets are
    /// rebuilt lazily by the next reader.
    pub fn publish(&self) -> bool {
        let changes = self.changes.load(Ordering::Acquire);
        if self.published.swap(changes, Ordering::AcqRel) == changes {
            return false;
        }
        self.generation.fetch_add(1, Ordering::AcqRel);
        true
    }

    fn build(&self, kind: Kind) -> Option<Arc<SignatureSet>> {
        let mut rows: Vec<(MediaId, Signature)> = self
            .lock()
            .records
            .sigs
            .iter()
            .filter(|(_, (k, _))| *k == kind)
            .map(|(id, (_, sig))| (*id, *sig))
            .collect();
        rows.retain(|(id, _)| (self.live)(*id));
        if rows.is_empty() {
            return None;
        }
        rows.sort_unstable_by_key(|(id, _)| *id);
        let row_of = rows
            .iter()
            .enumerate()
            .map(|(row, (id, _))| (*id, u32::try_from(row).unwrap_or(u32::MAX)))
            .collect();
        let index: Index = rows.into_iter().map(|(_, sig)| sig).collect();
        Some(Arc::new(SignatureSet { index, row_of }))
    }
}

impl SignatureSource for FeatureStore {
    fn snapshot(&self, kind: Kind) -> Option<Arc<SignatureSet>> {
        let generation = self.generation.load(Ordering::Acquire);
        let mut slabs = self.slabs.lock().unwrap_or_else(|e| e.into_inner());
        if slabs.built != generation {
            *slabs = Slabs {
                built: generation,
                ..Slabs::default()
            };
        }
        let slot = match kind {
            Kind::Photo => &mut slabs.photo,
            Kind::Video => &mut slabs.video,
        };
        if slot.is_none() {
            *slot = Some(self.build(kind));
        }
        slot.clone().flatten()
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

fn into_io(e: vaultfile::Error) -> io::Error {
    match e {
        vaultfile::Error::Io(e) => e,
        other => io::Error::other(other),
    }
}

#[cfg(test)]
mod tests;
