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
    sync::{Arc, RwLock},
};

use crate::{
    clock::{Clock, SystemClock},
    index::{Batch, Change, FileId, FileRecord, FileTable, Subscription},
    library::Library,
    meta::derived::PathAttrs,
    tasks::{BackgroundTask, Outcome, StatusCell, TaskId, TaskStatus},
};

use super::{
    doc::{RecordSource, SearchDoc},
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
        let r = self.get(id)?;
        let attrs = PathAttrs::of(&r.rel);
        let meta = r.meta.snapshot().map(|s| &s.metadata);
        Some(SearchDoc {
            kind: r.kind,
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
        })
    }
}

impl LiveSource {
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
}

pub const SEARCH_INDEX: TaskId = TaskId("search-index");

/// Updates this many files or more are reported to the status panel as a
/// run; smaller ones (an edit, a new file) just happen.
const REPORT_AT: usize = 64;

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
        Self {
            inner: RwLock::default(),
            status: StatusCell::new(clock),
        }
    }

    pub fn read(&self) -> std::sync::RwLockReadGuard<'_, Searchable> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Indexes the given records (`None` removes the file) and returns how
    /// many there were.
    pub fn apply(&self, updates: Vec<(FileId, Option<FileRecord>)>) -> usize {
        let changed = updates.len();
        if changed == 0 {
            return 0;
        }
        let total = u64::try_from(changed).unwrap_or(u64::MAX);
        let run = (changed >= REPORT_AT).then(|| self.status.start(total));
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Searchable { source, index } = &mut *guard;
        let mut moved = 0;
        for (done, (id, record)) in (1..).zip(updates) {
            let present = record.is_some();
            if source.set(id, record) {
                moved += 1;
            }
            match source.doc(id) {
                Some(doc) if present => index.upsert(id, &doc),
                _ => index.remove(id),
            }
            if let Some(run) = &run
                && done % 1024 == 0
            {
                run.progress(done, total);
            }
        }
        // Many files came or went: a rescan. Start the next one from a
        // compact fst.
        if moved * 4 >= source.len.max(1) {
            index.merge();
        }
        tracing::debug!(
            changed,
            files = source.len,
            delta_terms = index.delta_len(),
            merges = index.merges(),
            "search index updated"
        );
        if let Some(run) = run {
            run.finish(Outcome::Ok);
        }
        changed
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
                follow_feed(&search, feed, |batches| {
                    let lib = lib.upgrade()?;
                    Some(lib.index().with_files(|t| updates(t, batches)))
                });
            })?;
        Ok(())
    }
}

/// Applies batches until the feed closes or `read` gives up (the catalogue
/// is gone), acknowledging each run of batches once it is indexed.
fn follow_feed(
    search: &SearchService,
    mut feed: Subscription,
    read: impl Fn(&[Batch]) -> Option<Vec<(FileId, Option<FileRecord>)>>,
) {
    while let Some(first) = feed.blocking_recv() {
        let mut batches = vec![first];
        while let Some(more) = feed.try_recv() {
            batches.push(more);
        }
        let Some(updates) = read(&batches) else { break };
        search.apply(updates);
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
fn updates(table: &FileTable, batches: &[Batch]) -> Vec<(FileId, Option<FileRecord>)> {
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
        let g = self.read();
        Some(format!(
            "{} files, {} new terms, {} merges",
            g.source.len,
            g.index.delta_len(),
            g.index.merges()
        ))
    }
}
