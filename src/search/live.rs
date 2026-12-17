//! The running app's record source and search service.
//!
//! Files come from the catalogue's file list (diffed every 30 s until the
//! catalogue has a change feed); what they say comes from the metadata
//! store. Its change notifications reindex a file at once, so an edit or a
//! finished background read shows up in search without waiting. Studios,
//! collections and the folder performer come from the path
//! ([`PathAttrs`]), never from metadata.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};

use crate::{
    clock::{Clock, SystemClock},
    library::{FileEntry, Kind, Library},
    meta::{
        cache::{MetaCache, MetaState, to_ns},
        derived::PathAttrs,
        model::{Snapshot, Stamp},
    },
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
    /// First seen, Unix ns; 0 until the metadata store knows the file.
    added: i64,
    /// `None` while metadata is pending, unreadable or unsupported.
    snapshot: Option<Arc<Snapshot>>,
}

/// What search needs from the metadata store for one file.
pub trait MetaLookup {
    /// Date added (Unix ns) and the snapshot when it is ready.
    fn lookup(&self, rel: &str) -> Option<(i64, Option<Arc<Snapshot>>)>;
}

impl MetaLookup for MetaCache {
    fn lookup(&self, rel: &str) -> Option<(i64, Option<Arc<Snapshot>>)> {
        let r = self.get(rel)?;
        let snapshot = match r.state {
            MetaState::Ready(s) => Some(s),
            MetaState::Pending | MetaState::Unreadable(_) | MetaState::Unsupported => None,
        };
        Some((to_ns(r.added), snapshot))
    }
}

/// Files by a dense `u32` id. Ids go back on the free list only after the
/// index has removed them, so a stale posting never names another file.
#[derive(Debug, Default)]
pub struct LiveSource {
    by_rel: HashMap<String, u32>,
    docs: Vec<Option<LiveDoc>>,
    free: Vec<u32>,
}

impl RecordSource for LiveSource {
    type Id = u32;

    fn doc(&self, id: u32) -> Option<SearchDoc<'_>> {
        let d = self.docs.get(id as usize)?.as_ref()?;
        let attrs = PathAttrs::of(&d.rel);
        let meta = d.snapshot.as_deref().map(|s| &s.metadata);
        Some(SearchDoc {
            kind: d.kind,
            filename: d.rel.rsplit('/').next().unwrap_or(&d.rel),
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
            added: d.added,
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
    pub fn sync(&self, files: Vec<(PathBuf, FileEntry)>, meta: &impl MetaLookup) -> usize {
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
            let (added, snapshot) = meta.lookup(&f.rel).unwrap_or_default();
            source.docs[id as usize] = Some(LiveDoc {
                name_key: SortKey::new(&f.name),
                rel: f.rel,
                kind: f.kind,
                size: f.size,
                stamp: f.stamp,
                added,
                snapshot,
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

impl SearchService {
    /// Reindexes files whose metadata changed. Files the catalogue hasn't
    /// listed yet are left to the next [`SearchService::sync`].
    pub fn refresh(&self, rels: &HashSet<String>, meta: &impl MetaLookup) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let Searchable { source, index } = &mut *guard;
        for rel in rels {
            let Some(&id) = source.by_rel.get(rel) else {
                continue;
            };
            let (added, snapshot) = meta.lookup(rel).unwrap_or_default();
            if let Some(d) = source.docs[id as usize].as_mut() {
                d.added = added;
                d.snapshot = snapshot;
            }
            if let Some(doc) = source.doc(id) {
                index.upsert(id, &doc);
            }
        }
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

/// Keeps the index in step with the catalogue (polled) and the metadata
/// store (pushed).
pub fn keep_synced(lib: Arc<Library>, meta: Arc<MetaCache>, search: Arc<SearchService>) {
    // Subscribe before the first sync so no change falls between the two.
    let changes = meta.subscribe();
    let (m, s) = (Arc::clone(&meta), Arc::clone(&search));
    let spawned = std::thread::Builder::new()
        .name("search-meta".into())
        .spawn(move || {
            while let Ok(first) = changes.recv() {
                let mut rels = HashSet::from([first]);
                rels.extend(changes.try_iter());
                s.refresh(&rels, &*m);
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "search will only pick up metadata changes every sync");
    }
    tokio::spawn(async move {
        let mut every = tokio::time::interval(SYNC_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            let (lib, meta, search) = (Arc::clone(&lib), Arc::clone(&meta), Arc::clone(&search));
            let synced =
                tokio::task::spawn_blocking(move || search.sync(lib.files(), &*meta)).await;
            if let Err(error) = synced {
                tracing::warn!(%error, "search index sync failed");
            }
        }
    });
}
