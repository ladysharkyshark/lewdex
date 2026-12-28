//! Shared, process-lifetime media catalogue. Only the worker performs directory walks.
//! HTTP readers take a short read lock and never trigger a scan.
//!
//! Per-file data lives once, in the [`FileTable`]; folder [`Node`]s hold
//! [`FileId`]s in three pre-sorted orders (name, date added, size) plus cached
//! aggregates (count, cover, newest date added, total size). Every change to
//! the table is announced on the [`ChangeFeed`].
use parking_lot::{RwLock, RwLockReadGuard};
use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

use crate::{
    clock::Clock,
    library::{CardThumb, DirEntry, FileEntry, Kind},
    mediaid::MediaId,
    meta::model::Stamp,
    tasks::{Outcome, library::IndexTasks},
    text::SortKey,
};

mod feed;
mod page;
mod sidecar;
mod table;

pub use feed::{Change, ChangeFeed, Follower, Replay, Source, Update};
pub use page::{
    BadCursor, Cursor, Direction, FolderPlacement, Item, Order, Page, PageRequest, Position,
    SortBy, Tie,
};
pub(crate) use page::{newest_first, ordered_i64};
pub use sidecar::{ScanRules, Sidecar};
pub use table::{FileId, FileRecord, FileTable, MetaState};

const MAX_DEPTH: usize = 16;
const RECONCILE_EVERY: Duration = Duration::from_secs(60 * 60);
/// When the initial scan failed, the next full scan comes this soon.
const RETRY_FAILED_SCAN: Duration = Duration::from_secs(60);
const DEBOUNCE: Duration = Duration::from_millis(500);

/// A media file as a directory walk found it.
#[derive(Clone, Debug)]
pub struct ScannedFile {
    pub rel: String,
    pub kind: Kind,
    pub size: u64,
    pub stamp: Option<Stamp>,
    /// Birth time in nanoseconds since the Unix epoch, where the filesystem has one.
    pub btime_ns: Option<i64>,
    /// A video's still image beside it (see [`sidecar`]).
    pub still: Option<Sidecar>,
}

/// Decides the date added of a file the index hasn't seen before.
pub trait AddedSource: Send + Sync {
    fn added(&self, file: &ScannedFile) -> i64;
}

/// Birth time, else modification time, else now.
pub struct FirstSeen(pub Arc<dyn Clock>);

impl AddedSource for FirstSeen {
    fn added(&self, file: &ScannedFile) -> i64 {
        file.btime_ns
            .or_else(|| file.stamp.map(|s| s.mtime_ns))
            .unwrap_or_else(|| crate::clock::unix_ns(self.0.now()))
    }
}

/// The result of a directory walk, before it is merged into the catalogue.
#[derive(Default)]
struct ScanTree {
    nodes: HashMap<String, ScanNode>,
}

#[derive(Default)]
struct ScanNode {
    files: Vec<ScannedFile>,
    children: Vec<String>,
    /// The folder's own `cover.*` image.
    cover: Option<Sidecar>,
}

/// What a folder card shows.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Cover {
    File(FileId),
    /// The `cover.*` image of this folder (itself or a descendant).
    Folder(Arc<str>),
}

#[derive(Clone, Debug)]
struct Node {
    /// Collation key of the folder's own name.
    name_key: SortKey,
    /// Direct files, ascending by (file name key, id), (display key, id),
    /// (added, id) and (size, id).
    by_name: Vec<FileId>,
    by_title: Vec<FileId>,
    by_added: Vec<FileId>,
    by_size: Vec<FileId>,
    /// Child folder paths, ascending by name key.
    children: Vec<String>,
    /// Direct files that are videos.
    videos: usize,
    /// Media files in this folder, recursively.
    count: usize,
    /// The folder's own `cover.*` image.
    own_cover: Option<Sidecar>,
    /// Its own cover image, else the first file by name, else the cover of
    /// the first non-empty child.
    cover: Option<Cover>,
    /// Newest date added inside, recursively.
    newest: Option<i64>,
    /// Total size inside, recursively.
    total: u64,
}

#[derive(Default)]
struct Catalogue {
    nodes: HashMap<String, Node>,
    files: FileTable,
}

fn last_segment(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn parent_of(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(p, _)| p)
}

fn depth(rel: &str) -> usize {
    if rel.is_empty() {
        0
    } else {
        rel.matches('/').count() + 1
    }
}

impl Node {
    fn new(name: &str, children: Vec<String>, own_cover: Option<Sidecar>) -> Node {
        Node {
            name_key: SortKey::new(name),
            by_name: Vec::new(),
            by_title: Vec::new(),
            by_added: Vec::new(),
            by_size: Vec::new(),
            children,
            videos: 0,
            count: 0,
            own_cover,
            cover: None,
            newest: None,
            total: 0,
        }
    }
}

impl Catalogue {
    fn dir_entry(&self, rel: &str) -> Option<DirEntry> {
        let node = self.nodes.get(rel)?;
        let file = match node.cover {
            Some(Cover::File(id)) => self.files.get(id),
            _ => None,
        };
        (node.count > 0).then(|| DirEntry {
            name: last_segment(rel).to_owned(),
            rel: rel.to_owned(),
            count: node.count,
            cover: node.cover.as_ref().and_then(|c| match c {
                Cover::File(_) => file.map(|r| CardThumb::File(r.rel.to_string())),
                Cover::Folder(rel) => Some(CardThumb::Folder(rel.to_string())),
            }),
            shape: file.and_then(FileRecord::shape),
            total: node.total,
        })
    }

    /// Files under a section and how many non-empty folders it has (tests
    /// use it to wait for the catalogue).
    #[cfg(test)]
    fn stats(&self, section: &str) -> crate::library::Stats {
        let Some(node) = self.nodes.get(section) else {
            return crate::library::Stats {
                items: 0,
                groups: 0,
            };
        };
        crate::library::Stats {
            items: node.count,
            groups: node
                .children
                .iter()
                .filter(|c| self.nodes.get(*c).is_some_and(|n| n.count > 0))
                .count(),
        }
    }

    /// See [`LibraryIndex::siblings`].
    fn siblings(&self, rel: &str, limit: usize) -> Option<Vec<FileEntry>> {
        let id = self.files.id_of(rel)?;
        let node = self.nodes.get(parent_of(rel))?;
        let at = node.by_title.iter().position(|x| *x == id)?;
        let (before, after) = node.by_title.split_at(at);
        Some(
            after
                .iter()
                .skip(1)
                .chain(before)
                .take(limit)
                .filter_map(|id| Some(self.files.get(*id)?.entry()))
                .collect(),
        )
    }

    /// Whether `rel` is a sidecar image the scanner took out of its folder.
    fn is_sidecar(&self, rel: &str) -> bool {
        let Some(node) = self.nodes.get(parent_of(rel)) else {
            return false;
        };
        let name = last_segment(rel);
        node.own_cover.as_ref().is_some_and(|c| *c.name == *name)
            || node.by_name.iter().any(|id| {
                self.files
                    .get(*id)
                    .and_then(|r| r.still.as_ref())
                    .is_some_and(|s| *s.name == *name)
            })
    }

    /// Direct files of a folder, by name.
    #[cfg(test)]
    fn files_in(&self, rel: &str) -> Option<Vec<FileEntry>> {
        let node = self.nodes.get(rel)?;
        Some(
            node.by_title
                .iter()
                .filter_map(|id| Some(self.files.get(*id)?.entry()))
                .collect(),
        )
    }

    /// Replaces a successfully scanned subtree, keeping the ids of files whose
    /// path is unchanged, and updates all ancestor aggregates. Ids of removed
    /// files are retired at `generation`, which must be the generation the
    /// returned changes are published as. Callers must not invoke this with a
    /// failed or incomplete scan.
    fn replace_subtree(
        &mut self,
        rel: &str,
        tree: ScanTree,
        source: &dyn AddedSource,
        generation: u64,
    ) -> Vec<Change> {
        let mut old = HashSet::new();
        self.nodes.retain(|key, node| {
            let inside = within(key, rel);
            if inside {
                old.extend(node.by_name.iter().copied());
            }
            !inside
        });

        let mut changes = Vec::new();
        let mut paths = Vec::with_capacity(tree.nodes.len());
        for (path, scanned) in tree.nodes {
            debug_assert!(within(&path, rel), "{path} is outside {rel}");
            let mut node = Node::new(last_segment(&path), scanned.children, scanned.cover);
            for file in scanned.files {
                let id = match self.files.id_of(&file.rel) {
                    Some(id) if old.remove(&id) => {
                        let record = self.files.get_mut(id).expect("indexed id is live");
                        if (record.size, record.stamp, record.kind, &record.still)
                            != (file.size, file.stamp, file.kind, &file.still)
                        {
                            record.size = file.size;
                            record.stamp = file.stamp;
                            record.kind = file.kind;
                            record.still = file.still;
                            changes.push(Change::Changed(id));
                        }
                        id
                    }
                    // Listed twice by the walk (cannot happen for a real directory).
                    Some(_) => continue,
                    None => {
                        let record = FileRecord {
                            added: source.added(&file),
                            name_key: SortKey::new(last_segment(&file.rel)),
                            title_key: None,
                            rel: file.rel.into(),
                            kind: file.kind,
                            size: file.size,
                            stamp: file.stamp,
                            still: file.still,
                            meta: MetaState::Pending,
                            content: None,
                        };
                        let id = self.files.insert(record);
                        changes.push(Change::Added(id));
                        id
                    }
                };
                node.by_name.push(id);
            }
            self.nodes.insert(path.clone(), node);
            paths.push(path);
        }

        let mut removed: Vec<_> = old.into_iter().collect();
        removed.sort_unstable();
        for id in removed {
            if self.files.remove(id, generation).is_some() {
                changes.push(Change::Removed(id));
            }
        }

        // Descendants before ancestors.
        paths.sort_by_key(|p| std::cmp::Reverse(depth(p)));
        for path in &paths {
            self.sort_node(path);
            self.recompute(path);
        }
        self.recompute_ancestors(rel);
        changes
    }

    /// Re-sorts a node's file lists and child folders.
    fn sort_node(&mut self, rel: &str) {
        let Some(mut node) = self.nodes.remove(rel) else {
            return;
        };
        let files = &self.files;
        let record = |id: &FileId| files.get(*id).expect("indexed id is live");
        node.by_name
            .sort_by(|a, b| (&record(a).name_key, a).cmp(&(&record(b).name_key, b)));
        node.by_title.clone_from(&node.by_name);
        node.by_title
            .sort_by(|a, b| (record(a).display_key(), a).cmp(&(record(b).display_key(), b)));
        node.by_added.clone_from(&node.by_name);
        node.by_added.sort_by_key(|id| (record(id).added, *id));
        node.by_size.clone_from(&node.by_name);
        node.by_size.sort_by_key(|id| (record(id).size, *id));
        node.videos = node
            .by_name
            .iter()
            .filter(|id| record(id).kind == Kind::Video)
            .count();
        node.children
            .sort_by_cached_key(|c| SortKey::new(last_segment(c)));
        self.nodes.insert(rel.to_owned(), node);
    }

    /// Recomputes a node's aggregates from its files and (already current) children.
    fn recompute(&mut self, rel: &str) {
        let Some(node) = self.nodes.get(rel) else {
            return;
        };
        let mut count = node.by_name.len();
        let mut cover = if node.own_cover.is_some() {
            Some(Cover::Folder(rel.into()))
        } else {
            node.by_title.first().copied().map(Cover::File)
        };
        let mut newest = node
            .by_added
            .last()
            .and_then(|id| self.files.get(*id))
            .map(|r| r.added);
        let mut total: u64 = node
            .by_name
            .iter()
            .filter_map(|id| self.files.get(*id))
            .map(|r| r.size)
            .sum();
        for child in &node.children {
            if let Some(sub) = self.nodes.get(child) {
                count += sub.count;
                if cover.is_none() {
                    cover.clone_from(&sub.cover);
                }
                newest = newest.max(sub.newest);
                total = total.saturating_add(sub.total);
            }
        }
        if let Some(node) = self.nodes.get_mut(rel) {
            node.count = count;
            node.cover = cover;
            node.newest = newest;
            node.total = total;
        }
    }

    /// Recomputes `rel` and every folder above it.
    fn recompute_ancestors(&mut self, rel: &str) {
        let mut ancestor = rel;
        loop {
            self.recompute(ancestor);
            if ancestor.is_empty() {
                break;
            }
            ancestor = parent_of(ancestor);
        }
    }

    /// Applies metadata and date-added updates; returns the files that
    /// actually changed. Orders and aggregates are fixed once per folder.
    fn update_records(&mut self, updates: Vec<RecordUpdate>) -> Vec<Change> {
        let mut changes = Vec::new();
        let mut resort = HashSet::new();
        for update in updates {
            let Some(record) = self.files.get_mut(update.id) else {
                continue;
            };
            let mut changed = false;
            if let Some(meta) = update.meta
                && !record.meta.same(&meta)
            {
                let title_key = FileRecord::title_key_of(&meta);
                if title_key != record.title_key {
                    record.title_key = title_key;
                    resort.insert(record.parent().to_owned());
                }
                record.meta = meta;
                changed = true;
            }
            if let Some(content) = update.content
                && record.content != Some(content)
            {
                record.content = Some(content);
                changed = true;
            }
            if let Some(added) = update.added
                && record.added != added
            {
                record.added = added;
                resort.insert(record.parent().to_owned());
                changed = true;
            }
            if changed && !changes.contains(&Change::Changed(update.id)) {
                changes.push(Change::Changed(update.id));
            }
        }
        let mut resort: Vec<_> = resort.into_iter().collect();
        resort.sort_by_key(|p| std::cmp::Reverse(depth(p)));
        for parent in &resort {
            self.sort_node(parent);
        }
        for parent in &resort {
            self.recompute_ancestors(parent);
        }
        changes
    }
}

/// What the stores know about one file (see [`LibraryIndex::update_records`]);
/// `None` leaves a column as it is.
#[derive(Clone, Debug)]
pub struct RecordUpdate {
    pub id: FileId,
    pub meta: Option<MetaState>,
    /// Nanoseconds since the Unix epoch.
    pub added: Option<i64>,
    /// The content ID and the version of the file it is for.
    pub content: Option<(Stamp, MediaId)>,
}

/// The catalogue and the feed announcing its changes, shared with the worker.
struct Shared {
    catalogue: RwLock<Catalogue>,
    feed: ChangeFeed,
    source: Box<dyn AddedSource>,
    rules: ScanRules,
}

impl Shared {
    #[cfg(test)]
    fn new(source: Box<dyn AddedSource>) -> Self {
        Self::with_rules(source, ScanRules::default())
    }

    fn with_rules(source: Box<dyn AddedSource>, rules: ScanRules) -> Self {
        Self {
            catalogue: RwLock::new(Catalogue::default()),
            feed: ChangeFeed::default(),
            source,
            rules,
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, Catalogue> {
        self.catalogue.read()
    }

    /// Merges finished scans under one lock and announces the changes.
    fn apply(&self, replacements: Vec<(String, ScanTree)>) {
        let mut cat = self.catalogue.write();
        for (rel, tree) in replacements {
            cat.files.reclaim(self.feed.acked());
            let generation = self.feed.generation() + 1;
            let changes = cat.replace_subtree(&rel, tree, &*self.source, generation);
            self.feed.publish(changes);
        }
    }

    fn update_records(&self, updates: Vec<RecordUpdate>) -> usize {
        let mut cat = self.catalogue.write();
        let changes = cat.update_records(updates);
        let n = changes.len();
        self.feed.publish(changes);
        n
    }
}

pub struct LibraryIndex {
    shared: Arc<Shared>,
    tasks: IndexTasks,
    // Retain the sender so the worker stays alive for the lifetime of the index.
    _sender: mpsc::Sender<Message>,
}

enum Message {
    Event(Event),
    WatchError(String),
    /// A full rescan asked for by hand (see [`IndexTasks::rescan`]).
    Rescan,
}

impl LibraryIndex {
    /// Scans `root` and starts watching it. Dates added for files the index
    /// hasn't seen come from `source` (for example a store that remembers
    /// when it first saw them).
    pub fn start_with(
        root: PathBuf,
        clock: &Arc<dyn Clock>,
        source: Box<dyn AddedSource>,
        rules: ScanRules,
    ) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let callback_tx = tx.clone();
        let rescan_tx = tx.clone();
        let tasks = IndexTasks::new(clock, move || rescan_tx.send(Message::Rescan).is_ok());
        // Register before the initial scan so events during startup are queued.
        // Watcher creation can fail on unsupported mounts; reconciliation still works.
        let watcher = match notify::recommended_watcher(move |event: notify::Result<Event>| {
            let message = match event {
                Ok(event) => Message::Event(event),
                Err(error) => Message::WatchError(error.to_string()),
            };
            let _ = callback_tx.send(message);
        }) {
            Ok(mut watcher) => {
                if let Err(error) = watcher.watch(&root, RecursiveMode::Recursive) {
                    tracing::warn!(%error, "filesystem watch unavailable; periodic reconciliation remains active");
                    tasks.watcher.unavailable(&error.to_string());
                }
                Some(watcher)
            }
            Err(error) => {
                tracing::warn!(%error, "filesystem watcher creation failed; periodic reconciliation remains active");
                tasks.watcher.unavailable(&error.to_string());
                None
            }
        };
        // Do not publish a partial index if a directory is unreadable: start
        // empty instead (nothing is pruned from an empty library) and retry
        // soon.
        let mut initial = ScanTree::default();
        let pass = tasks.scan.start("Initial scan");
        let shared = Arc::new(Shared::with_rules(source, rules));
        let started = Instant::now();
        let retry_soon = match scan(&root, "", 0, rules, &mut initial) {
            Ok(()) => {
                shared.apply(vec![(String::new(), initial)]);
                tracing::info!(
                    files = shared.read().files.len(),
                    elapsed_ms = started.elapsed().as_millis(),
                    "library scanned"
                );
                pass.finish(Outcome::Ok);
                false
            }
            Err(error) => {
                tracing::error!(%error, retry_s = RETRY_FAILED_SCAN.as_secs(), "initial library scan failed; starting empty");
                pass.finish(Outcome::Failed(format!(
                    "{error}; retrying in {} s",
                    RETRY_FAILED_SCAN.as_secs()
                )));
                true
            }
        };
        let worker = Arc::clone(&shared);
        let worker_tasks = tasks.clone();
        thread::Builder::new()
            .name("media-index".into())
            .spawn(move || {
                run(root, &worker, rx, watcher, &worker_tasks, retry_soon);
            })?;
        Ok(Self {
            shared,
            tasks,
            _sender: tx,
        })
    }

    pub fn tasks(&self) -> &IndexTasks {
        &self.tasks
    }

    /// Videos and photos in the folder `dir`, at any depth.
    pub fn count(&self, dir: &str) -> usize {
        self.shared.read().nodes.get(dir).map_or(0, |n| n.count)
    }

    #[cfg(test)]
    pub fn stats(&self, section: &str) -> crate::library::Stats {
        self.shared.read().stats(section)
    }

    /// Every indexed file, in no particular order.
    pub fn files(&self) -> Vec<FileEntry> {
        self.shared
            .read()
            .files
            .iter()
            .map(|(_, r)| r.entry())
            .collect()
    }

    /// Up to `limit` other files in `rel`'s folder (not in subfolders), by
    /// name: the ones after it first, then from the top. `None` if the file
    /// isn't indexed.
    pub fn siblings(&self, rel: &str, limit: usize) -> Option<Vec<FileEntry>> {
        self.shared.read().siblings(rel, limit)
    }

    /// Whether `rel` is a sidecar image (a folder cover or a video's still),
    /// which is not a library file of its own.
    pub fn is_sidecar(&self, rel: &str) -> bool {
        self.shared.read().is_sidecar(rel)
    }

    /// The still image beside the video at `rel`, as last scanned.
    pub fn still_of(&self, rel: &str) -> Option<Sidecar> {
        let cat = self.shared.read();
        cat.files.get(cat.files.id_of(rel)?)?.still.clone()
    }

    /// The `cover.*` image of the folder at `rel`, as last scanned.
    pub fn folder_cover(&self, rel: &str) -> Option<Sidecar> {
        self.shared.read().nodes.get(rel)?.own_cover.clone()
    }

    /// Every folder with a `cover.*` image, with that image.
    pub fn folder_covers(&self) -> Vec<(String, Sidecar)> {
        self.shared
            .read()
            .nodes
            .iter()
            .filter_map(|(rel, n)| Some((rel.clone(), n.own_cover.clone()?)))
            .collect()
    }

    /// Every video still image, with the folder it is in.
    pub fn video_stills(&self) -> Vec<(String, Sidecar)> {
        let cat = self.shared.read();
        let mut stills: Vec<_> = cat
            .files
            .iter()
            .filter_map(|(_, r)| Some((r.parent().to_owned(), r.still.clone()?)))
            .collect();
        // Videos that share a stem share the image.
        stills.sort_by(|a, b| (&a.0, &a.1.name).cmp(&(&b.0, &b.1.name)));
        stills.dedup();
        stills
    }

    /// One page of a folder's contents.
    pub fn page(&self, rel: &str, request: &PageRequest) -> Option<Page> {
        self.shared.read().page(rel, request)
    }

    /// Runs `f` with read access to the file table. Keep it short: the
    /// index can't change while `f` runs.
    pub fn with_files<R>(&self, f: impl FnOnce(&FileTable) -> R) -> R {
        f(&self.shared.read().files)
    }

    /// Stores metadata and dates added (in one batch) and announces the
    /// files that changed. Returns how many did.
    pub fn update_records(&self, updates: Vec<RecordUpdate>) -> usize {
        self.shared.update_records(updates)
    }
}

fn run(
    root: PathBuf,
    shared: &Shared,
    rx: mpsc::Receiver<Message>,
    _watcher: Option<RecommendedWatcher>,
    tasks: &IndexTasks,
    retry_soon: bool,
) {
    let mut next_full = Instant::now()
        + if retry_soon {
            RETRY_FAILED_SCAN
        } else {
            RECONCILE_EVERY
        };
    loop {
        let timeout = next_full.saturating_duration_since(Instant::now());
        match rx.recv_timeout(timeout) {
            Ok(first) => {
                let mut dirty = HashSet::new();
                let mut full = false;
                let mut rescan = false;
                report(&first, tasks, &mut rescan);
                collect(first, &root, &mut dirty, &mut full);
                // Collect bursts before scanning. No concurrent scans can run.
                let deadline = Instant::now() + DEBOUNCE;
                while let Ok(message) =
                    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                {
                    report(&message, tasks, &mut rescan);
                    collect(message, &root, &mut dirty, &mut full);
                }
                if rescan {
                    let run = tasks.rescan.start();
                    run.finish(reconcile(&root, shared));
                    next_full = Instant::now() + RECONCILE_EVERY;
                } else if full {
                    let run = tasks
                        .scan
                        .start("Full reconciliation after a watcher error");
                    run.finish(reconcile(&root, shared));
                    next_full = Instant::now() + RECONCILE_EVERY;
                } else if !dirty.is_empty() {
                    let run = tasks.scan.start(match dirty.len() {
                        1 => "Update of 1 folder".to_owned(),
                        n => format!("Update of {n} folders"),
                    });
                    run.finish(refresh(&root, shared, dirty));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let run = tasks.scan.start("Hourly reconciliation");
                run.finish(reconcile(&root, shared));
                next_full = Instant::now() + RECONCILE_EVERY;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// Tells the status panel about a message before [`collect`] plans the work.
fn report(message: &Message, tasks: &IndexTasks, rescan: &mut bool) {
    match message {
        Message::Rescan => *rescan = true,
        Message::WatchError(error) => tasks.watcher.error(error),
        Message::Event(event) if !matches!(event.kind, notify::EventKind::Access(_)) => {
            tasks.watcher.event();
        }
        Message::Event(_) => {}
    }
}

fn collect(message: Message, root: &Path, dirty: &mut HashSet<String>, full: &mut bool) {
    match message {
        Message::WatchError(error) => {
            tracing::warn!(%error, "filesystem watcher error; scheduling full reconciliation");
            *full = true;
        }
        // Handled by `report`.
        Message::Rescan => {}
        Message::Event(event) => {
            // Reading/streaming media must never invalidate the catalogue.
            if matches!(event.kind, notify::EventKind::Access(_)) {
                return;
            }
            // An event may refer to a removed path; scan its existing parent.
            // For directory rename events both old and new parents are included.
            if event.paths.is_empty() {
                *full = true;
            }
            for path in event.paths {
                if path == root {
                    *full = true;
                } else if let Some(parent) = path.parent()
                    && let Ok(rel) = parent.strip_prefix(root)
                    && let Some(rel) = relative(rel)
                {
                    dirty.insert(rel);
                }
            }
        }
    }
}

fn relative(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for part in path.components() {
        let std::path::Component::Normal(part) = part else {
            return None;
        };
        let name = part.to_str()?;
        if name.starts_with('.') {
            return None;
        }
        parts.push(name);
    }
    Some(parts.join("/"))
}

fn reconcile(root: &Path, shared: &Shared) -> Outcome {
    let mut next = ScanTree::default();
    let started = Instant::now();
    match scan(root, "", 0, shared.rules, &mut next) {
        Ok(()) => {
            let folders = next.nodes.len();
            shared.apply(vec![(String::new(), next)]);
            tracing::info!(
                folders,
                files = shared.read().files.len(),
                elapsed_ms = started.elapsed().as_millis(),
                "library index reconciled"
            );
            Outcome::Ok
        }
        Err(error) => {
            tracing::warn!(%error, "reconciliation failed; retaining previous index");
            Outcome::Failed(format!("{error}; kept the previous index"))
        }
    }
}

fn within(path: &str, parent: &str) -> bool {
    parent.is_empty()
        || path == parent
        || path
            .strip_prefix(parent)
            .is_some_and(|tail| tail.starts_with('/'))
}

fn coalesce(dirty: HashSet<String>) -> Vec<String> {
    let mut dirs: Vec<_> = dirty.into_iter().collect();
    dirs.sort(); // deterministic, including when paths have equal lengths
    let mut chosen: Vec<String> = Vec::new();
    for dir in dirs {
        if !chosen.iter().any(|parent| within(&dir, parent)) {
            chosen.push(dir);
        }
    }
    chosen
}

fn refresh(root: &Path, shared: &Shared, dirty: HashSet<String>) -> Outcome {
    // A missing directory means its parent must be rescanned to remove the
    // stale child reference. Do not mistake other I/O errors for deletions.
    let mut pending = dirty;
    let mut replacements: Vec<(String, ScanTree)> = Vec::new();
    let mut failed = 0_usize;
    while !pending.is_empty() {
        let chosen = coalesce(std::mem::take(&mut pending));
        for rel in chosen {
            if replacements.iter().any(|(path, _)| within(&rel, path)) {
                continue;
            }
            // Outside every section: not part of the library.
            if !rel.is_empty() && crate::sections::defs::defs().of(&rel).is_none() {
                continue;
            }
            let path = root.join(&rel);
            let mut replacement = ScanTree::default();
            match scan(&path, &rel, depth(&rel), shared.rules, &mut replacement) {
                Ok(()) => {
                    // Only a successful ancestor scan can supersede prepared children.
                    replacements.retain(|(path, _)| !within(path, &rel));
                    replacements.push((rel, replacement));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound && !rel.is_empty() => {
                    pending.insert(parent_of(&rel).to_owned());
                }
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "index update failed; retaining previous data");
                    failed += 1;
                }
            }
        }
    }
    // A whole burst is published under one lock, after all successful scans.
    if !replacements.is_empty() {
        shared.apply(replacements);
    }
    match failed {
        0 => Outcome::Ok,
        1 => Outcome::Failed("1 folder could not be read; kept its previous contents".into()),
        n => Outcome::Failed(format!(
            "{n} folders could not be read; kept their previous contents"
        )),
    }
}

fn scan(
    path: &Path,
    rel: &str,
    depth: usize,
    rules: ScanRules,
    out: &mut ScanTree,
) -> io::Result<()> {
    scan_dir(path, rel, depth, rules, out, &mut Vec::new()).map(drop)
}

/// The identity of a directory (device and inode, symlinks followed), to
/// notice a symlink that leads back into the path being walked.
fn dir_id(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    (meta.dev(), meta.ino())
}

/// `error` with the path it concerns in its message.
fn at(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

/// Walks one directory into `out`. False if it was skipped (a symlink loop).
///
/// Failing to *read* a directory fails the walk, so a transient error never
/// publishes a library with files missing (and the metadata pass never drops
/// their records). An entry that can't be looked at is not a reason to stop:
/// a broken symlink, a file with no permission or a non-UTF-8 name is
/// skipped with a warning.
fn scan_dir(
    path: &Path,
    rel: &str,
    depth: usize,
    rules: ScanRules,
    out: &mut ScanTree,
    ancestors: &mut Vec<(u64, u64)>,
) -> io::Result<bool> {
    if depth > MAX_DEPTH {
        return Ok(false);
    }
    let id = dir_id(&std::fs::metadata(path).map_err(|e| at(path, e))?);
    if ancestors.contains(&id) {
        tracing::warn!(path = %path.display(), "symlink loops back into its own folder; skipped");
        return Ok(false);
    }
    ancestors.push(id);
    let walked = walk(path, rel, depth, rules, out, ancestors);
    ancestors.pop();
    walked.map(|()| true)
}

fn walk(
    path: &Path,
    rel: &str,
    depth: usize,
    rules: ScanRules,
    out: &mut ScanTree,
    ancestors: &mut Vec<(u64, u64)>,
) -> io::Result<()> {
    let mut node = ScanNode::default();
    for entry in std::fs::read_dir(path).map_err(|e| at(path, e))? {
        let entry = entry.map_err(|e| at(path, e))?;
        let Ok(name) = entry.file_name().into_string() else {
            let skipped = entry.path();
            tracing::warn!(path = %skipped.display(), "file name is not UTF-8; skipped");
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        // At the top, only sections: folders with a usable section.toml.
        if rel.is_empty() && crate::sections::defs::defs().get(&name).is_none() {
            continue;
        }
        let path = entry.path();
        // Follow symlinks, matching the original library's behavior.
        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "cannot look at this entry (a broken symlink?); skipped");
                continue;
            }
        };
        let child = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if meta.is_dir() {
            if depth >= MAX_DEPTH {
                tracing::warn!(path = %path.display(), max = MAX_DEPTH, "folder nested too deep; skipped");
                continue;
            }
            match scan_dir(&path, &child, depth + 1, rules, out, ancestors) {
                Ok(true) => node.children.push(child),
                Ok(false) => {}
                // Permanent, and nothing in it could be listed before either.
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    tracing::warn!(%error, "cannot read folder; skipped");
                }
                Err(error) => return Err(error),
            }
        } else if meta.is_file()
            && let Some(kind) = Kind::from_path(&path)
        {
            node.files.push(ScannedFile {
                rel: child,
                kind,
                size: meta.len(),
                stamp: Stamp::of(&meta),
                btime_ns: meta.created().ok().map(crate::clock::unix_ns),
                still: None,
            });
        }
    }
    node.cover = sidecar::split(&mut node.files, rules);
    out.nodes.insert(rel.to_owned(), node);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared_from(base: &Path) -> Shared {
        let mut tree = ScanTree::default();
        scan(base, "", 0, ScanRules::default(), &mut tree).unwrap();
        let shared = Shared::new(Box::new(FirstSeen(Arc::new(crate::clock::SystemClock))));
        shared.apply(vec![(String::new(), tree)]);
        shared
    }

    #[test]
    fn aggregates_and_navigates() {
        let tmp = crate::testutil::scratch();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("pro/studio")).unwrap();
        std::fs::write(base.join("pro/studio/a.mp4"), b"a").unwrap();
        std::fs::create_dir_all(base.join(crate::library::AMATEUR)).unwrap();
        let shared = shared_from(base);
        let cat = shared.read();
        assert_eq!(cat.stats(crate::library::PRO).items, 1);
        assert_eq!(
            cat.dir_entry("pro/studio")
                .unwrap()
                .cover
                .as_ref()
                .map(CardThumb::rel),
            Some("pro/studio/a.mp4")
        );
        assert_eq!(cat.files_in("pro/studio").unwrap().len(), 1);
        let a = cat.files.id_of("pro/studio/a.mp4").unwrap();
        assert!(cat.files.get(a).unwrap().added != 0);
    }

    #[test]
    fn sidecars_cover_folders_and_follow_their_videos() {
        let tmp = crate::testutil::scratch();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("pro/studio/set")).unwrap();
        std::fs::write(base.join("pro/studio/a.mp4"), b"a").unwrap();
        std::fs::write(base.join("pro/studio/set/cover.jpg"), b"c").unwrap();
        std::fs::write(base.join("pro/studio/set/b.mkv"), b"b").unwrap();
        std::fs::write(base.join("pro/studio/set/b.png"), b"s").unwrap();
        let shared = shared_from(base);
        {
            let cat = shared.read();
            assert_eq!(cat.files.len(), 2, "sidecars are not files");
            assert!(cat.is_sidecar("pro/studio/set/cover.jpg"));
            assert!(cat.is_sidecar("pro/studio/set/b.png"));
            assert!(!cat.is_sidecar("pro/studio/set/b.mkv"));
            assert_eq!(
                cat.dir_entry("pro/studio/set").unwrap().cover,
                Some(CardThumb::Folder("pro/studio/set".into()))
            );
            // A folder with files of its own uses them before a child's cover.
            assert_eq!(
                cat.dir_entry("pro/studio").unwrap().cover,
                Some(CardThumb::File("pro/studio/a.mp4".into()))
            );
            // One without takes its first child's: here, the file.
            assert_eq!(
                cat.dir_entry("pro").unwrap().cover,
                Some(CardThumb::File("pro/studio/a.mp4".into()))
            );
        }

        // Replacing the still changes the video.
        let mut sub = shared.feed.subscribe_holding_ids();
        std::fs::write(base.join("pro/studio/set/b.png"), b"longer").unwrap();
        refresh(base, &shared, HashSet::from(["pro/studio/set".to_owned()]));
        let b = shared.read().files.id_of("pro/studio/set/b.mkv").unwrap();
        let batch = sub.try_recv().expect("a batch");
        assert_eq!(*batch.changes, [Change::Changed(b)]);

        // Without its video, a still is a photo again.
        std::fs::remove_file(base.join("pro/studio/set/b.mkv")).unwrap();
        refresh(base, &shared, HashSet::from(["pro/studio/set".to_owned()]));
        assert!(shared.read().files.id_of("pro/studio/set/b.png").is_some());

        // A child's cover image passes up to a folder with no files.
        std::fs::remove_file(base.join("pro/studio/a.mp4")).unwrap();
        refresh(base, &shared, HashSet::from(["pro/studio".to_owned()]));
        assert_eq!(
            shared.read().dir_entry("pro").unwrap().cover,
            Some(CardThumb::Folder("pro/studio/set".into()))
        );
    }

    #[test]
    fn unreadable_entries_are_skipped_not_fatal() {
        let tmp = crate::testutil::scratch();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("pro/studio")).unwrap();
        std::fs::write(base.join("pro/studio/a.mp4"), b"a").unwrap();
        // A dangling symlink, once enough to stop the server starting.
        std::os::unix::fs::symlink(base.join("gone.mp4"), base.join("pro/studio/broken.mp4"))
            .unwrap();
        std::os::unix::fs::symlink(base.join("gone"), base.join("pro/missing-folder")).unwrap();
        let shared = shared_from(base);
        let cat = shared.read();
        assert_eq!(cat.stats(crate::library::PRO).items, 1);
        assert!(cat.files.id_of("pro/studio/a.mp4").is_some());
        assert!(cat.files.id_of("pro/studio/broken.mp4").is_none());
    }

    #[test]
    fn symlink_loops_are_walked_once() {
        let tmp = crate::testutil::scratch();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("pro/studio/sub")).unwrap();
        std::fs::write(base.join("pro/studio/a.mp4"), b"a").unwrap();
        std::fs::write(base.join("pro/studio/sub/b.mp4"), b"b").unwrap();
        // Two links back up the tree: unguarded, 2^16 copies of it.
        std::os::unix::fs::symlink(base.join("pro/studio"), base.join("pro/studio/sub/up"))
            .unwrap();
        std::os::unix::fs::symlink(base.join("pro"), base.join("pro/studio/sub/top")).unwrap();
        let shared = shared_from(base);
        let cat = shared.read();
        assert_eq!(cat.files.len(), 2);
        assert!(cat.files_in("pro/studio/sub/up").is_none());
        // A link to a sibling (no loop) is still followed.
        drop(cat);
        std::fs::create_dir_all(base.join("pro/other")).unwrap();
        std::fs::write(base.join("pro/other/c.mp4"), b"c").unwrap();
        std::os::unix::fs::symlink(base.join("pro/other"), base.join("pro/studio/alias")).unwrap();
        let shared = shared_from(base);
        assert!(
            shared
                .read()
                .files
                .id_of("pro/studio/alias/c.mp4")
                .is_some()
        );
    }

    #[test]
    fn refresh_updates_ancestor_counts_and_covers() {
        let tmp = crate::testutil::scratch();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("pro/studio")).unwrap();
        let shared = shared_from(base);
        assert_eq!(shared.read().stats("pro").items, 0);
        std::fs::write(base.join("pro/studio/new.mp4"), b"video").unwrap();
        refresh(base, &shared, HashSet::from(["pro/studio".to_owned()]));
        assert_eq!(shared.read().stats("pro").items, 1);
        assert_eq!(
            shared
                .read()
                .dir_entry("pro/studio")
                .unwrap()
                .cover
                .as_ref()
                .map(CardThumb::rel),
            Some("pro/studio/new.mp4")
        );
        std::fs::remove_file(base.join("pro/studio/new.mp4")).unwrap();
        refresh(base, &shared, HashSet::from(["pro/studio".to_owned()]));
        assert_eq!(shared.read().stats("pro").items, 0);
    }

    #[test]
    fn only_sections_are_scanned() {
        let tmp = crate::testutil::scratch();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("pro/studio")).unwrap();
        std::fs::create_dir_all(base.join("other/x")).unwrap();
        std::fs::write(base.join("pro/studio/a.mp4"), b"a").unwrap();
        std::fs::write(base.join("other/x/b.mp4"), b"b").unwrap();
        std::fs::write(base.join("loose.mp4"), b"c").unwrap();
        let shared = shared_from(base);
        let files = || shared.read().files.len();
        assert_eq!(files(), 1);
        assert!(shared.read().dir_entry("other").is_none());
        // A change the watcher reports outside every section is ignored too.
        std::fs::write(base.join("other/x/c.mp4"), b"c").unwrap();
        refresh(base, &shared, HashSet::from(["other/x".to_owned()]));
        refresh(base, &shared, HashSet::from([String::new()]));
        assert_eq!(files(), 1);
        assert!(shared.read().files.id_of("pro/studio/a.mp4").is_some());
    }

    #[test]
    fn rescans_keep_ids_and_report_changes() {
        let tmp = crate::testutil::scratch();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("pro")).unwrap();
        std::fs::write(base.join("pro/keep.mp4"), b"1").unwrap();
        std::fs::write(base.join("pro/grow.mp4"), b"1").unwrap();
        std::fs::write(base.join("pro/gone.mp4"), b"1").unwrap();
        let shared = shared_from(base);
        let mut sub = shared.feed.subscribe_holding_ids();
        let id = |rel: &str| shared.read().files.id_of(rel);
        let (keep, grow, gone) = (
            id("pro/keep.mp4").unwrap(),
            id("pro/grow.mp4").unwrap(),
            id("pro/gone.mp4").unwrap(),
        );
        std::fs::write(base.join("pro/grow.mp4"), b"1234").unwrap();
        std::fs::remove_file(base.join("pro/gone.mp4")).unwrap();
        std::fs::write(base.join("pro/new.mp4"), b"1").unwrap();
        reconcile(base, &shared);
        assert_eq!(id("pro/keep.mp4"), Some(keep));
        assert_eq!(id("pro/grow.mp4"), Some(grow));
        let new = id("pro/new.mp4").unwrap();
        let batch = sub.try_recv().unwrap();
        let mut changes = batch.changes.to_vec();
        changes.sort_by_key(|c| format!("{c:?}"));
        assert_eq!(
            changes,
            [
                Change::Added(new),
                Change::Changed(grow),
                Change::Removed(gone)
            ]
        );
        // An unchanged rescan announces nothing.
        reconcile(base, &shared);
        assert!(sub.try_recv().is_none());
    }

    #[test]
    fn removing_directory_refreshes_parent_without_leaving_orphans() {
        let tmp = crate::testutil::scratch();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("pro/studio/collection")).unwrap();
        std::fs::write(base.join("pro/studio/collection/a.mp4"), b"a").unwrap();
        let shared = shared_from(base);
        std::fs::remove_dir_all(base.join("pro/studio")).unwrap();
        refresh(base, &shared, HashSet::from(["pro/studio".to_owned()]));
        let snapshot = shared.read();
        assert_eq!(snapshot.stats("pro").items, 0);
        assert!(!snapshot.nodes.contains_key("pro/studio"));
        assert!(!snapshot.nodes.contains_key("pro/studio/collection"));
        assert_eq!(snapshot.files.len(), 0);
    }

    #[test]
    fn failed_reconciliation_keeps_last_good_snapshot() {
        let tmp = crate::testutil::scratch();
        let base = tmp.path().join("media");
        std::fs::create_dir_all(base.join("pro")).unwrap();
        std::fs::write(base.join("pro/a.mp4"), b"video").unwrap();
        let shared = shared_from(&base);
        std::fs::remove_dir_all(&base).unwrap();
        reconcile(&base, &shared);
        assert_eq!(shared.read().stats("pro").items, 1);
    }
}

#[cfg(test)]
mod task_tests {
    use super::*;
    use crate::tasks::{BackgroundTask, TaskStatus};

    #[test]
    fn triggered_rescan_runs_on_the_worker_and_reports_back() {
        let tmp = crate::testutil::scratch();
        std::fs::create_dir_all(tmp.path().join("pro")).unwrap();
        let clock: Arc<dyn Clock> = Arc::new(crate::clock::SystemClock);
        let index = LibraryIndex::start_with(
            tmp.path().to_owned(),
            &clock,
            Box::new(FirstSeen(Arc::clone(&clock))),
            ScanRules::default(),
        )
        .unwrap();
        let tasks = index.tasks();
        assert!(matches!(
            tasks.scan.status(),
            TaskStatus::Finished {
                outcome: Outcome::Ok,
                ..
            }
        ));
        assert_eq!(tasks.scan.detail().as_deref(), Some("Initial scan"));

        tasks.rescan.trigger().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while tasks.rescan.status().is_running() {
            assert!(Instant::now() < deadline, "rescan never finished");
            thread::sleep(Duration::from_millis(20));
        }
        assert!(matches!(
            tasks.rescan.status(),
            TaskStatus::Finished {
                outcome: Outcome::Ok,
                ..
            }
        ));
        tasks.rescan.trigger().unwrap();
    }
}

#[cfg(test)]
#[path = "index/tests.rs"]
mod pure_tests;
