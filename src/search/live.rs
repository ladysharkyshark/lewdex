//! The running app's record source and search service.
//!
//! The index follows the catalogue's change feed: files and what their
//! metadata says arrive as catalogue records (the catalogue itself follows
//! the metadata store), so a new file, an edit or a finished background read
//! shows up in search as soon as the catalogue has it. Studios, collections
//! and the folder performer come from the path ([`PathAttrs`]), never from
//! metadata.

use std::{
    borrow::Cow,
    collections::BTreeSet,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Instant,
};

use tokio::sync::{Semaphore, SemaphorePermit};

use crate::{
    clock::{Clock, SystemClock},
    index::{Batch, Change, FileId, FileRecord, FileTable, Subscription},
    library::Library,
    meta::derived::PathAttrs,
    tasks::{BackgroundTask, Outcome, StatusCell, TaskId, TaskStatus},
};

use super::{
    doc::{RecordSource, SearchDoc, SortFields},
    index::SearchIndex,
};

/// Catalogue records by their [`FileId`]. The catalogue only reuses an id
/// after search has acknowledged its removal, so a stale posting never names
/// another file.
#[derive(Debug, Default)]
pub struct LiveSource {
    docs: Vec<Option<FileRecord>>,
    len: usize,
}

impl RecordSource for LiveSource {
    type Id = FileId;

    fn doc(&self, id: FileId) -> Option<SearchDoc<'_>> {
        self.get(id).map(doc_of)
    }

    fn sort_fields(&self, id: FileId) -> Option<SortFields<'_>> {
        self.sort_fields_of(id)
    }
}

/// What search (and the recommender) reads of a catalogue record: its
/// metadata plus what the path says.
pub fn doc_of(r: &FileRecord) -> SearchDoc<'_> {
    let attrs = PathAttrs::of(&r.rel);
    let meta = r.meta.snapshot().map(|s| &s.metadata);
    SearchDoc {
        kind: r.kind,
        section: crate::sections::section_of(&r.rel).unwrap_or(""),
        filename: r.name(),
        title: meta.and_then(|m| m.title.as_deref()),
        performers: match meta {
            Some(m) => attrs.performers(m),
            None => attrs.performer.into_iter().collect(),
        },
        studios: attrs.studios,
        collections: attrs.collections,
        tags: meta.map_or_else(Vec::new, |m| m.tags.iter().map(String::as_str).collect()),
        description: meta.and_then(|m| m.description.as_deref()),
        date: meta.and_then(|m| m.date.as_deref()),
        added: r.added,
        size: r.size,
        name_key: r.display_key().as_bytes(),
        filename_key: r.name_key.as_bytes(),
    }
}

impl LiveSource {
    fn sort_fields_of(&self, id: FileId) -> Option<SortFields<'_>> {
        let r = self.get(id)?;
        Some(SortFields {
            name_key: r.display_key().as_bytes(),
            filename_key: r.name_key.as_bytes(),
            added: r.added,
            size: r.size,
        })
    }

    fn get(&self, id: FileId) -> Option<&FileRecord> {
        self.docs.get(id.0 as usize)?.as_ref()
    }

    pub fn rel(&self, id: FileId) -> Option<&str> {
        Some(&self.get(id)?.rel)
    }

    /// Stores or forgets one record; true if a file was added or removed.
    fn set(&mut self, id: FileId, record: Option<FileRecord>) -> bool {
        let slot = id.0 as usize;
        if self.docs.len() <= slot {
            self.docs.resize_with(slot + 1, || None);
        }
        let had = self.docs[slot].is_some();
        let has = record.is_some();
        self.docs[slot] = record;
        match (had, has) {
            (false, true) => self.len += 1,
            (true, false) => self.len -= 1,
            _ => {}
        }
        had != has
    }
}

#[derive(Debug, Default)]
pub struct Searchable {
    pub source: LiveSource,
    pub index: SearchIndex<FileId>,
}

/// The index and its source behind one lock, so searches always see a
/// consistent pair. Also the "Search index" entry of the status panel.
pub struct SearchService {
    inner: RwLock<Searchable>,
    status: StatusCell,
    /// What the status panel shows, kept outside the lock: the panel polls
    /// on the async workers and must never wait for a long update.
    files: AtomicUsize,
    delta_terms: AtomicUsize,
    merges: AtomicU64,
    /// Searches running at once (each is CPU-bound).
    queries: Semaphore,
}

pub const SEARCH_INDEX: TaskId = TaskId("search-index");

/// Updates this many files or more are reported to the status panel as a
/// run; smaller ones (an edit, a new file) just happen.
const REPORT_AT: usize = 64;

/// Updates applied per hold of the write lock, so searches never wait long
/// behind a rescan.
const CHUNK: usize = 1024;

impl Default for SearchService {
    fn default() -> Self {
        Self::new(Arc::new(SystemClock))
    }
}

impl std::fmt::Debug for SearchService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchService")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl SearchService {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
        Self {
            inner: RwLock::default(),
            status: StatusCell::new(clock),
            files: AtomicUsize::new(0),
            delta_terms: AtomicUsize::new(0),
            merges: AtomicU64::new(0),
            queries: Semaphore::new(cores),
        }
    }

    /// A slot for one search; searches beyond the number of cores wait.
    pub async fn slot(&self) -> Option<SemaphorePermit<'_>> {
        self.queries.acquire().await.ok()
    }

    pub fn read(&self) -> std::sync::RwLockReadGuard<'_, Searchable> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Indexes the given records (`None` removes the file) and returns how
    /// many there were. Large batches are applied [`CHUNK`] files per hold
    /// of the write lock: a search in between sees part of the batch, as it
    /// would had the changes arrived one by one.
    pub fn apply(&self, updates: Vec<(FileId, Option<FileRecord>)>) -> usize {
        let changed = updates.len();
        if changed == 0 {
            return 0;
        }
        let started = Instant::now();
        let total = u64::try_from(changed).unwrap_or(u64::MAX);
        let run = (changed >= REPORT_AT).then(|| self.status.start(total));
        let mut moved = 0;
        let mut done = 0_u64;
        let mut updates = updates.into_iter().peekable();
        while updates.peek().is_some() {
            let mut guard = self.write();
            let Searchable { source, index } = &mut *guard;
            for (id, record) in updates.by_ref().take(CHUNK) {
                let present = record.is_some();
                if source.set(id, record) {
                    moved += 1;
                }
                match source.doc(id) {
                    Some(doc) if present => index.upsert(id, &doc),
                    _ => index.remove(id),
                }
            }
            self.publish(&guard);
            drop(guard);
            done += u64::try_from(CHUNK).unwrap_or(u64::MAX);
            if let Some(run) = &run {
                run.progress(done.min(total), total);
            }
        }
        let mut guard = self.write();
        // Many files came or went: a rescan. Start the next one from a
        // compact fst.
        if moved * 4 >= guard.source.len.max(1) {
            guard.index.merge();
        }
        self.publish(&guard);
        let files = guard.source.len;
        drop(guard);
        let elapsed_ms = started.elapsed().as_millis();
        if changed >= REPORT_AT {
            tracing::info!(changed, files, elapsed_ms, "search index updated");
        } else {
            tracing::debug!(changed, files, elapsed_ms, "search index updated");
        }
        if let Some(run) = run {
            run.finish(Outcome::Ok);
        }
        changed
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Searchable> {
        self.inner.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Copies what the status panel shows out of the lock.
    fn publish(&self, s: &Searchable) {
        self.files.store(s.source.len, Ordering::Relaxed);
        self.delta_terms
            .store(s.index.delta_len(), Ordering::Relaxed);
        self.merges.store(s.index.merges(), Ordering::Relaxed);
    }

    /// Keeps the index in step with the catalogue: loads every file it has
    /// now, then applies its change feed on a thread of its own.
    pub fn follow(self: &Arc<Self>, lib: &Arc<Library>) -> std::io::Result<()> {
        let (feed, records) = lib.index().subscribe_with(|t| {
            t.iter()
                .map(|(id, r)| (id, Some(r.clone())))
                .collect::<Vec<_>>()
        });
        let (search, lib) = (Arc::clone(self), Arc::downgrade(lib));
        std::thread::Builder::new()
            .name("search-index".into())
            .spawn(move || {
                search.apply(records);
                follow_feed(
                    feed,
                    |batches| {
                        let lib = lib.upgrade()?;
                        Some(lib.index().with_files(|t| updates(t, batches)))
                    },
                    |updates| {
                        search.apply(updates);
                    },
                );
            })?;
        Ok(())
    }
}

/// Applies batches until the feed closes or `read` gives up (the catalogue
/// is gone), acknowledging each run of batches once `apply` has taken it.
/// Shared by every follower of the catalogue that keeps per-file state.
pub fn follow_feed(
    mut feed: Subscription,
    read: impl Fn(&[Batch]) -> Option<Vec<(FileId, Option<FileRecord>)>>,
    apply: impl Fn(Vec<(FileId, Option<FileRecord>)>),
) {
    while let Some(first) = feed.blocking_recv() {
        let mut batches = vec![first];
        while let Some(more) = feed.try_recv() {
            batches.push(more);
        }
        let Some(updates) = read(&batches) else { break };
        apply(updates);
        if let Some(last) = batches.last() {
            feed.ack(last.generation);
        }
    }
}

/// The current record (or `None`: removed) of every file the batches
/// touch. Reading the table now rather than replaying each change is safe:
/// an id the batches name still belongs to the same file, because the
/// catalogue only reuses an id after this follower has acknowledged its
/// removal.
pub fn updates(table: &FileTable, batches: &[Batch]) -> Vec<(FileId, Option<FileRecord>)> {
    let touched: BTreeSet<FileId> = batches
        .iter()
        .flat_map(|b| b.changes.iter())
        .map(|c| match *c {
            Change::Added(id) | Change::Changed(id) | Change::Removed(id) => id,
        })
        .collect();
    touched
        .into_iter()
        .map(|id| (id, table.get(id).cloned()))
        .collect()
}

impl BackgroundTask for SearchService {
    fn id(&self) -> TaskId {
        SEARCH_INDEX
    }

    fn status(&self) -> TaskStatus {
        self.status.get()
    }

    fn label(&self) -> Cow<'static, str> {
        Cow::Borrowed("Search index")
    }

    fn detail(&self) -> Option<String> {
        Some(format!(
            "{} files, {} new terms, {} merges",
            self.files.load(Ordering::Relaxed),
            self.delta_terms.load(Ordering::Relaxed),
            self.merges.load(Ordering::Relaxed)
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use super::*;

    #[test]
    fn the_status_panel_never_waits_for_the_index() {
        let search = Arc::new(SearchService::default());
        let held = search.write();
        let (tx, rx) = mpsc::channel();
        let polled = Arc::clone(&search);
        std::thread::spawn(move || tx.send(polled.detail()).unwrap());
        let detail = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("detail() returned while an update held the lock");
        assert_eq!(detail.unwrap(), "0 files, 0 new terms, 0 merges");
        drop(held);
    }
}
