//! Shared, process-lifetime media catalogue. Only the worker performs directory walks.
//! HTTP readers take a short read lock and never trigger a scan.
use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{Arc, RwLock, mpsc},
    thread,
    time::{Duration, Instant},
};

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

use crate::{
    clock::Clock,
    library::{DirEntry, FileEntry, Kind, Listing, Stats},
    meta::model::Stamp,
    tasks::{Outcome, library::IndexTasks},
};

const MAX_DEPTH: usize = 16;
const RECONCILE_EVERY: Duration = Duration::from_secs(60 * 60);
const DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Clone, Default)]
struct Node {
    files: Vec<FileEntry>,
    children: Vec<String>,
    count: usize,
    cover: Option<String>,
}

impl Node {
    fn sort_entries(&mut self) {
        self.files.sort_by_cached_key(|f| f.name.to_lowercase());
        self.children
            .sort_by_cached_key(|s| s.rsplit('/').next().unwrap_or(s).to_lowercase());
    }
}

#[derive(Default)]
struct Catalogue {
    nodes: HashMap<String, Node>,
}

impl Catalogue {
    fn list(&self, rel: &str) -> Option<Listing> {
        let node = self.nodes.get(rel)?;
        let dirs = node
            .children
            .iter()
            .filter_map(|child| {
                let summary = self.nodes.get(child)?;
                (summary.count > 0).then(|| DirEntry {
                    name: child.rsplit('/').next().unwrap_or(child).to_owned(),
                    rel: child.clone(),
                    count: summary.count,
                    cover: summary.cover.clone(),
                })
            })
            .collect();
        Some(Listing {
            dirs,
            files: node.files.clone(),
        })
    }

    fn stats(&self, section: &str) -> Stats {
        Stats {
            items: self.nodes.get(section).map_or(0, |n| n.count),
            groups: self.list(section).map_or(0, |l| l.dirs.len()),
        }
    }

    /// Replace a successfully scanned subtree and update all ancestor summaries.
    /// Callers must not invoke this with a failed or incomplete scan.
    fn replace_subtree(&mut self, rel: &str, replacement: Catalogue) {
        self.nodes.retain(|key, _| !within(key, rel));
        self.nodes.extend(replacement.nodes);
        let mut ancestor = rel;
        loop {
            self.recompute(ancestor);
            if ancestor.is_empty() {
                break;
            }
            ancestor = ancestor.rsplit_once('/').map_or("", |(p, _)| p);
        }
    }

    fn recompute(&mut self, rel: &str) {
        let Some(node) = self.nodes.get(rel) else {
            return;
        };
        let mut count = node.files.len();
        let mut cover = node.files.first().map(|f| f.rel.clone());
        for child in &node.children {
            if let Some(sub) = self.nodes.get(child) {
                count += sub.count;
                if cover.is_none() {
                    cover = sub.cover.clone();
                }
            }
        }
        if let Some(node) = self.nodes.get_mut(rel) {
            node.count = count;
            node.cover = cover;
        }
    }
}

pub struct LibraryIndex {
    catalogue: Arc<RwLock<Catalogue>>,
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
    pub fn start(root: PathBuf, clock: &Arc<dyn Clock>) -> io::Result<Self> {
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
        // Do not publish a partial index if a directory is unreadable.
        let mut initial = Catalogue::default();
        let pass = tasks.scan.start("Initial scan");
        scan(&root, "", 0, &mut initial)?;
        pass.finish(Outcome::Ok);
        let catalogue = Arc::new(RwLock::new(initial));
        let shared = Arc::clone(&catalogue);
        let worker_tasks = tasks.clone();
        thread::Builder::new()
            .name("media-index".into())
            .spawn(move || {
                run(root, shared, rx, watcher, worker_tasks);
            })?;
        Ok(Self {
            catalogue,
            tasks,
            _sender: tx,
        })
    }

    pub fn tasks(&self) -> &IndexTasks {
        &self.tasks
    }

    pub fn list(&self, rel: &str) -> Option<Listing> {
        self.catalogue
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list(rel)
    }

    pub fn stats(&self, section: &str) -> Stats {
        self.catalogue
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .stats(section)
    }

    /// Every indexed file, in no particular order.
    pub fn files(&self) -> Vec<FileEntry> {
        self.catalogue
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .nodes
            .values()
            .flat_map(|n| n.files.iter().cloned())
            .collect()
    }

    pub fn siblings(&self, parent: &str) -> Option<Vec<FileEntry>> {
        self.catalogue
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .nodes
            .get(parent)
            .map(|n| n.files.clone())
    }
}

fn run(
    root: PathBuf,
    shared: Arc<RwLock<Catalogue>>,
    rx: mpsc::Receiver<Message>,
    _watcher: Option<RecommendedWatcher>,
    tasks: IndexTasks,
) {
    let mut next_full = Instant::now() + RECONCILE_EVERY;
    loop {
        let timeout = next_full.saturating_duration_since(Instant::now());
        match rx.recv_timeout(timeout) {
            Ok(first) => {
                let mut dirty = HashSet::new();
                let mut full = false;
                let mut rescan = false;
                report(&first, &tasks, &mut rescan);
                collect(first, &root, &mut dirty, &mut full);
                // Collect bursts before scanning. No concurrent scans can run.
                let deadline = Instant::now() + DEBOUNCE;
                while let Ok(message) =
                    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                {
                    report(&message, &tasks, &mut rescan);
                    collect(message, &root, &mut dirty, &mut full);
                }
                if rescan {
                    let run = tasks.rescan.start();
                    run.finish(reconcile(&root, &shared));
                    next_full = Instant::now() + RECONCILE_EVERY;
                } else if full {
                    let run = tasks
                        .scan
                        .start("Full reconciliation after a watcher error");
                    run.finish(reconcile(&root, &shared));
                    next_full = Instant::now() + RECONCILE_EVERY;
                } else if !dirty.is_empty() {
                    let run = tasks.scan.start(match dirty.len() {
                        1 => "Update of 1 folder".to_owned(),
                        n => format!("Update of {n} folders"),
                    });
                    run.finish(refresh(&root, &shared, dirty));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let run = tasks.scan.start("Hourly reconciliation");
                run.finish(reconcile(&root, &shared));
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
        // Handled by `report`.
        Message::Rescan => {}
        Message::WatchError(error) => {
            tracing::warn!(%error, "filesystem watcher error; scheduling full reconciliation");
            *full = true;
        }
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

fn publish(shared: &RwLock<Catalogue>, next: Catalogue) {
    *shared.write().unwrap_or_else(|e| e.into_inner()) = next;
}

fn reconcile(root: &Path, shared: &RwLock<Catalogue>) -> Outcome {
    let mut next = Catalogue::default();
    match scan(root, "", 0, &mut next) {
        Ok(()) => {
            publish(shared, next);
            tracing::debug!("library index reconciled");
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

fn refresh(root: &Path, shared: &RwLock<Catalogue>, dirty: HashSet<String>) -> Outcome {
    // A missing directory means its parent must be rescanned to remove the
    // stale child reference. Do not mistake other I/O errors for deletions.
    let mut pending = dirty;
    let mut replacements = Vec::new();
    let mut failed = 0_usize;
    while !pending.is_empty() {
        let chosen = coalesce(std::mem::take(&mut pending));
        for rel in chosen {
            if replacements
                .iter()
                .any(|(path, _): &(String, Catalogue)| within(&rel, path))
            {
                continue;
            }
            let depth = if rel.is_empty() {
                0
            } else {
                rel.split('/').count()
            };
            let path = root.join(&rel);
            let mut replacement = Catalogue::default();
            match scan(&path, &rel, depth, &mut replacement) {
                Ok(()) => {
                    // Only a successful ancestor scan can supersede prepared children.
                    replacements.retain(|(path, _): &(String, Catalogue)| !within(path, &rel));
                    replacements.push((rel, replacement));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound && !rel.is_empty() => {
                    let parent = rel.rsplit_once('/').map_or("", |(p, _)| p);
                    pending.insert(parent.to_owned());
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
        let mut index = shared.write().unwrap_or_else(|e| e.into_inner());
        for (rel, replacement) in replacements {
            index.replace_subtree(&rel, replacement);
        }
    }
    match failed {
        0 => Outcome::Ok,
        1 => Outcome::Failed("1 folder could not be read; kept its previous contents".into()),
        n => Outcome::Failed(format!(
            "{n} folders could not be read; kept their previous contents"
        )),
    }
}

fn scan(path: &Path, rel: &str, depth: usize, out: &mut Catalogue) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    let mut node = Node::default();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        // Follow symlinks, matching the original library's behavior.
        let meta = std::fs::metadata(&path)?;
        let child = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if meta.is_dir() {
            if depth < MAX_DEPTH {
                scan(&path, &child, depth + 1, out)?;
                node.children.push(child);
            }
        } else if meta.is_file()
            && let Some(kind) = Kind::from_path(&path)
        {
            node.files.push(FileEntry {
                name,
                rel: child,
                kind,
                size: meta.len(),
                stamp: Stamp::of(&meta),
            });
        }
    }
    node.sort_entries();
    out.nodes.insert(rel.to_owned(), node);
    out.recompute(rel);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aggregates_and_navigates() {
        let base = std::env::temp_dir().join(format!(
            "pornvault-index-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("pro/studio")).unwrap();
        std::fs::write(base.join("pro/studio/a.mp4"), b"a").unwrap();
        std::fs::create_dir_all(base.join(crate::library::AMATEUR)).unwrap();
        let mut cat = Catalogue::default();
        scan(&base, "", 0, &mut cat).unwrap();
        assert_eq!(cat.stats(crate::library::PRO).items, 1);
        assert_eq!(
            cat.list(crate::library::PRO).unwrap().dirs[0]
                .cover
                .as_deref(),
            Some("pro/studio/a.mp4")
        );
        assert_eq!(cat.list("pro/studio").unwrap().files.len(), 1);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn refresh_updates_ancestor_counts_and_covers() {
        let base = std::env::temp_dir().join(format!("pornvault-refresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("pro/studio")).unwrap();
        let mut initial = Catalogue::default();
        scan(&base, "", 0, &mut initial).unwrap();
        let shared = RwLock::new(initial);
        assert_eq!(shared.read().unwrap().stats("pro").items, 0);
        std::fs::write(base.join("pro/studio/new.mp4"), b"video").unwrap();
        refresh(&base, &shared, HashSet::from(["pro/studio".to_owned()]));
        assert_eq!(shared.read().unwrap().stats("pro").items, 1);
        assert_eq!(
            shared.read().unwrap().list("pro").unwrap().dirs[0]
                .cover
                .as_deref(),
            Some("pro/studio/new.mp4")
        );
        std::fs::remove_file(base.join("pro/studio/new.mp4")).unwrap();
        refresh(&base, &shared, HashSet::from(["pro/studio".to_owned()]));
        assert_eq!(shared.read().unwrap().stats("pro").items, 0);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn removing_directory_refreshes_parent_without_leaving_orphans() {
        let base = std::env::temp_dir().join(format!("pornvault-remove-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("pro/studio/collection")).unwrap();
        std::fs::write(base.join("pro/studio/collection/a.mp4"), b"a").unwrap();
        let mut initial = Catalogue::default();
        scan(&base, "", 0, &mut initial).unwrap();
        let shared = RwLock::new(initial);
        std::fs::remove_dir_all(base.join("pro/studio")).unwrap();
        refresh(&base, &shared, HashSet::from(["pro/studio".to_owned()]));
        let snapshot = shared.read().unwrap();
        assert_eq!(snapshot.stats("pro").items, 0);
        assert!(!snapshot.nodes.contains_key("pro/studio"));
        assert!(!snapshot.nodes.contains_key("pro/studio/collection"));
        drop(snapshot);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn failed_reconciliation_keeps_last_good_snapshot() {
        let base = std::env::temp_dir().join(format!("pornvault-failure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("pro")).unwrap();
        std::fs::write(base.join("pro/a.mp4"), b"video").unwrap();
        let mut initial = Catalogue::default();
        scan(&base, "", 0, &mut initial).unwrap();
        let shared = RwLock::new(initial);
        std::fs::remove_dir_all(&base).unwrap();
        reconcile(&base, &shared);
        assert_eq!(shared.read().unwrap().stats("pro").items, 1);
    }

    #[test]
    fn triggered_rescan_runs_on_the_worker_and_reports_back() {
        use crate::tasks::{BackgroundTask, TaskStatus, Triggerable};

        let base = std::env::temp_dir().join(format!("pornvault-rescan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("pro")).unwrap();
        let clock: Arc<dyn Clock> = Arc::new(crate::clock::SystemClock);
        let index = LibraryIndex::start(base.clone(), &clock).unwrap();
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
        drop(index);
        std::fs::remove_dir_all(base).unwrap();
    }
}

#[cfg(test)]
#[path = "index/tests.rs"]
mod pure_tests;
