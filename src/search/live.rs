//! The running app's record source and search service.
//!
//! STAND-IN: until the file table (plan step 2) and metadata store (step 3)
//! land, documents are built from the catalogue's file list alone: file
//! name, path-derived studios, collections and folder performer, size, and
//! mtime as "date added". Titles, performers, tags, descriptions and release
//! dates from metadata arrive when this adapter switches to `FileTable` and
//! the metadata store's change feed. The index itself doesn't change.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};

use crate::{
    clock::{Clock, SystemClock},
    library::{AMATEUR, FileEntry, Kind, Library, PRO},
    meta::model::Stamp,
    tasks::{BackgroundTask, Outcome, StatusCell, TaskId, TaskStatus},
    text::SortKey,
};

use super::{
    doc::{RecordSource, SearchDoc},
    index::SearchIndex,
};

/// How often the stand-in re-reads the catalogue's file list.
pub const SYNC_EVERY: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct LiveDoc {
    rel: String,
    kind: Kind,
    size: u64,
    stamp: Option<Stamp>,
    name_key: SortKey,
}

/// Files by a dense `u32` id. Ids go back on the free list only after the
/// index has removed them, so a stale posting never names another file.
#[derive(Debug, Default)]
pub struct LiveSource {
    by_rel: HashMap<String, u32>,
    docs: Vec<Option<LiveDoc>>,
    free: Vec<u32>,
}

/// Path-derived attributes: `pro/<Studio>/<Sub>/…/file` gives the studio
/// chain; `amateur/<Person>/<Collection>/…/file` gives the folder performer
/// and the collection chain.
pub fn path_parts(rel: &str) -> (Vec<&str>, Vec<&str>, Vec<&str>) {
    let segs: Vec<&str> = rel.split('/').collect();
    let dirs = segs
        .get(1..segs.len().saturating_sub(1))
        .unwrap_or_default();
    match segs.first().copied() {
        Some(PRO) => (dirs.to_vec(), Vec::new(), Vec::new()),
        Some(AMATEUR) => match dirs.split_first() {
            Some((person, rest)) => (Vec::new(), vec![*person], rest.to_vec()),
            None => Default::default(),
        },
        _ => Default::default(),
    }
}

impl RecordSource for LiveSource {
    type Id = u32;

    fn doc(&self, id: u32) -> Option<SearchDoc<'_>> {
        let d = self.docs.get(id as usize)?.as_ref()?;
        let (studios, performers, collections) = path_parts(&d.rel);
        Some(SearchDoc {
            kind: d.kind,
            filename: d.rel.rsplit('/').next().unwrap_or(&d.rel),
            title: None,
            performers,
            studios,
            collections,
            tags: Vec::new(),
            description: None,
            date: None,
            added: d.stamp.map_or(0, |s| s.mtime_ns),
            size: d.size,
            name_key: d.name_key.as_bytes(),
        })
    }
}

impl LiveSource {
    pub fn rel(&self, id: u32) -> Option<&str> {
        Some(&self.docs.get(id as usize)?.as_ref()?.rel)
    }
}

#[derive(Debug, Default)]
pub struct Searchable {
    pub source: LiveSource,
    pub index: SearchIndex<u32>,
}

/// The index and its source behind one lock, so searches always see a
/// consistent pair. Also the "Search index" entry of the status panel.
pub struct SearchService {
    inner: RwLock<Searchable>,
    status: StatusCell,
}

pub const SEARCH_INDEX: TaskId = TaskId("search-index");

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

    /// Brings the index in line with `files`: new and changed files are
    /// (re)indexed, vanished ones removed. Returns how many changed.
    pub fn sync(&self, files: Vec<(PathBuf, FileEntry)>) -> usize {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Searchable { source, index } = &mut *guard;
        let present: HashSet<&str> = files.iter().map(|(_, f)| f.rel.as_str()).collect();
        let gone: Vec<String> = source
            .by_rel
            .keys()
            .filter(|r| !present.contains(r.as_str()))
            .cloned()
            .collect();
        let todo: Vec<FileEntry> = files
            .into_iter()
            .map(|(_, f)| f)
            .filter(|f| {
                source.by_rel.get(&f.rel).is_none_or(|&id| {
                    !source.docs[id as usize]
                        .as_ref()
                        .is_some_and(|d| d.stamp == f.stamp && d.size == f.size)
                })
            })
            .collect();
        let changed = gone.len() + todo.len();
        if changed == 0 {
            return 0;
        }
        let total = u64::try_from(changed).unwrap_or(u64::MAX);
        let run = self.status.start(total);
        for rel in gone {
            if let Some(id) = source.by_rel.remove(&rel) {
                index.remove(id);
                source.docs[id as usize] = None;
                source.free.push(id);
            }
        }
        let mut done = 0;
        for f in todo {
            let id = match source.by_rel.get(&f.rel) {
                Some(&id) => id,
                None => {
                    let id = source.free.pop().unwrap_or_else(|| {
                        source.docs.push(None);
                        u32::try_from(source.docs.len() - 1).expect("fewer than 2^32 files")
                    });
                    source.by_rel.insert(f.rel.clone(), id);
                    id
                }
            };
            source.docs[id as usize] = Some(LiveDoc {
                name_key: SortKey::new(&f.name),
                rel: f.rel,
                kind: f.kind,
                size: f.size,
                stamp: f.stamp,
            });
            if let Some(doc) = source.doc(id) {
                index.upsert(id, &doc);
            }
            done += 1;
            if done % 1024 == 0 {
                run.progress(done, total);
            }
        }
        // A big change is a rescan: start the next one from a compact fst.
        if changed * 4 >= source.by_rel.len().max(1) {
            index.merge();
        }
        tracing::debug!(
            changed,
            files = source.by_rel.len(),
            delta_terms = index.delta_len(),
            merges = index.merges(),
            "search index synced"
        );
        run.finish(Outcome::Ok);
        changed
    }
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
            g.source.by_rel.len(),
            g.index.delta_len(),
            g.index.merges()
        ))
    }
}

/// Keeps the index in step with the catalogue (stand-in for the change feed).
pub async fn keep_synced(lib: Arc<Library>, search: Arc<SearchService>) {
    let mut every = tokio::time::interval(SYNC_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let (lib, search) = (Arc::clone(&lib), Arc::clone(&search));
        let synced = tokio::task::spawn_blocking(move || search.sync(lib.files())).await;
        match synced {
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "search index sync failed"),
        }
    }
}
