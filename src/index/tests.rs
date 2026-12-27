//! Deterministic, filesystem-free tests for catalogue and event-planning logic.
use super::*;
use notify::event::{CreateKind, ModifyKind, RemoveKind};
use std::sync::Barrier;

fn scanned(rel: &str, size: u64) -> ScannedFile {
    ScannedFile {
        rel: rel.to_string(),
        kind: Kind::from_path(Path::new(rel)).expect("test media extension"),
        size,
        stamp: None,
        btime_ns: None,
        still: None,
    }
}

/// A node's path, its files as `(rel, size)`, and its child directory paths.
type Entry<'a> = (&'a str, &'a [(&'a str, u64)], &'a [&'a str]);

fn tree(entries: &[Entry<'_>]) -> ScanTree {
    let mut tree = ScanTree::default();
    for (path, files, children) in entries {
        tree.nodes.insert(
            (*path).to_string(),
            ScanNode {
                files: files
                    .iter()
                    .map(|(rel, size)| scanned(rel, *size))
                    .collect(),
                children: children.iter().map(|s| s.to_string()).collect(),
                cover: None,
            },
        );
    }
    tree
}

/// Date added in tests: the file size, so orders are easy to predict.
struct SizeAsAdded;

impl AddedSource for SizeAsAdded {
    fn added(&self, file: &ScannedFile) -> i64 {
        i64::try_from(file.size).unwrap()
    }
}

/// The same merge the scanner uses, without any I/O.
fn catalogue(entries: &[Entry<'_>]) -> Catalogue {
    let mut cat = Catalogue::default();
    cat.replace("", tree(entries));
    cat
}

fn shared(entries: &[Entry<'_>]) -> Shared {
    let shared = Shared::new(Box::new(SizeAsAdded));
    shared.apply(vec![(String::new(), tree(entries))]);
    shared
}

struct Listing {
    dirs: Vec<DirEntry>,
    files: Vec<FileEntry>,
}

trait TestExt {
    fn list(&self, rel: &str) -> Option<Listing>;
    fn replace(&mut self, rel: &str, tree: ScanTree) -> Vec<Change>;
}

impl TestExt for Catalogue {
    fn list(&self, rel: &str) -> Option<Listing> {
        let node = self.nodes.get(rel)?;
        Some(Listing {
            dirs: node
                .children
                .iter()
                .filter_map(|c| self.dir_entry(c))
                .collect(),
            files: self.files_in(rel)?,
        })
    }

    fn replace(&mut self, rel: &str, tree: ScanTree) -> Vec<Change> {
        self.replace_subtree(rel, tree, &SizeAsAdded, 1)
    }
}

fn cover(cat: &Catalogue, rel: &str) -> Option<String> {
    cover_rel(cat, cat.nodes.get(rel)?.cover.as_ref()?)
}

/// A file cover's path, or `<folder>/cover` for a folder's own image.
fn cover_rel(cat: &Catalogue, cover: &Cover) -> Option<String> {
    match cover {
        Cover::File(id) => Some(cat.files.get(*id)?.rel.to_string()),
        Cover::Folder(rel) => Some(format!("{rel}/cover")),
    }
}

const SAMPLE: &[Entry<'static>] = &[
    ("", &[], &["amateur", "pro"]),
    ("amateur", &[], &["amateur/Ada"]),
    ("amateur/Ada", &[("amateur/Ada/pic.JPG", 12)], &[]),
    ("pro", &[], &["pro/Empty", "pro/Studio", "pro/Zed"]),
    ("pro/Empty", &[], &[]),
    (
        "pro/Studio",
        &[("pro/Studio/first.mp4", 20), ("pro/Studio/second.png", 30)],
        &["pro/Studio/Set"],
    ),
    ("pro/Studio/Set", &[("pro/Studio/Set/third.mkv", 40)], &[]),
    ("pro/Zed", &[("pro/Zed/last.webm", 50)], &[]),
];

const ONLY: &[Entry<'static>] = &[("", &[], &["pro"]), ("pro", &[("pro/only.mp4", 1)], &[])];

fn sample() -> Catalogue {
    catalogue(SAMPLE)
}

fn assert_invariants(cat: &Catalogue) {
    let mut seen = HashSet::new();
    for (path, n) in &cat.nodes {
        let record = |id: &FileId| cat.files.get(*id).expect("node ids are live");
        for id in &n.by_name {
            assert!(seen.insert(*id), "{id:?} listed twice");
            assert_eq!(record(id).parent(), path);
        }
        let by = |list: &[FileId], key: &dyn Fn(&FileId) -> Vec<u8>| {
            let mut sorted = n.by_name.clone();
            sorted.sort_by_key(|id| (key(id), *id));
            assert_eq!(list, sorted, "order of {path}");
        };
        by(&n.by_name, &|id| record(id).name_key.as_bytes().to_vec());
        by(&n.by_added, &|id| {
            (record(id).added.cast_unsigned() ^ (1 << 63))
                .to_be_bytes()
                .to_vec()
        });
        by(&n.by_size, &|id| record(id).size.to_be_bytes().to_vec());
        let mut expected = n.by_name.len();
        let mut cover = if n.own_cover.is_some() {
            Some(Cover::Folder(path.as_str().into()))
        } else {
            n.by_name.first().copied().map(Cover::File)
        };
        let mut newest = n.by_name.iter().map(|id| record(id).added).max();
        let mut total: u64 = n.by_name.iter().map(|id| record(id).size).sum();
        for child in &n.children {
            let sub = cat.nodes.get(child).expect("referenced child exists");
            expected += sub.count;
            if cover.is_none() {
                cover.clone_from(&sub.cover);
            }
            newest = newest.max(sub.newest);
            total += sub.total;
            assert_eq!(parent_of(child), path);
        }
        assert_eq!(n.count, expected, "count for {path}");
        assert_eq!(n.cover, cover, "cover for {path}");
        assert_eq!(n.newest, newest, "newest for {path}");
        assert_eq!(n.total, total, "total for {path}");
        assert_eq!(
            n.videos,
            n.by_name
                .iter()
                .filter(|id| record(id).kind == Kind::Video)
                .count()
        );
    }
    assert_eq!(
        seen.len(),
        cat.files.len(),
        "every live file sits in a node"
    );
}

#[test]
fn sorting_is_case_insensitive_for_files_and_directories() {
    let cat = catalogue(&[
        (
            "pro",
            &[("pro/z.mp4", 1), ("pro/B.mp4", 1), ("pro/a.mp4", 1)],
            &["pro/zeta", "pro/Beta", "pro/alpha"],
        ),
        ("pro/zeta", &[("pro/zeta/one.mp4", 1)], &[]),
        ("pro/Beta", &[("pro/Beta/one.mp4", 1)], &[]),
        ("pro/alpha", &[("pro/alpha/one.mp4", 1)], &[]),
    ]);
    let listing = cat.list("pro").unwrap();
    let names: Vec<_> = listing.files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["a.mp4", "B.mp4", "z.mp4"]);
    let names: Vec<_> = listing.dirs.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["alpha", "Beta", "zeta"]);
    assert_eq!(cover(&cat, "pro").as_deref(), Some("pro/a.mp4"));
    assert_invariants(&cat);
}

#[test]
fn cover_uses_first_sorted_nonempty_descendant() {
    let cat = catalogue(&[
        ("pro", &[], &["pro/zeta", "pro/Alpha", "pro/empty"]),
        ("pro/zeta", &[("pro/zeta/z.mp4", 1)], &[]),
        ("pro/Alpha", &[("pro/Alpha/a.mp4", 1)], &[]),
        ("pro/empty", &[], &[]),
    ]);
    assert_eq!(cover(&cat, "pro").as_deref(), Some("pro/Alpha/a.mp4"));
    assert_invariants(&cat);
}

#[test]
fn empty_catalogue_has_no_listing_and_zero_stats() {
    let cat = Catalogue::default();
    assert!(cat.list("").is_none());
    assert!(cat.list("pro").is_none());
    assert_eq!(cat.stats("pro").items, 0);
    assert_eq!(cat.stats("pro").groups, 0);
}

#[test]
fn existing_empty_directory_has_empty_listing() {
    let cat = catalogue(&[("", &[], &["pro"]), ("pro", &[], &[])]);
    let list = cat.list("pro").unwrap();
    assert!(list.files.is_empty());
    assert!(list.dirs.is_empty());
    assert_invariants(&cat);
}

#[test]
fn recursive_counts_and_groups_are_distinct() {
    let cat = sample();
    assert_eq!(cat.stats("pro").items, 4);
    assert_eq!(cat.stats("pro").groups, 2); // Empty is hidden.
    assert_eq!(cat.stats("amateur").items, 1);
    assert_eq!(cat.stats("amateur").groups, 1);
    assert_eq!(cat.nodes["pro/Studio"].count, 3);
    assert_eq!(cat.nodes[""].count, 5);
    assert_invariants(&cat);
}

#[test]
fn direct_file_wins_over_descendant_cover() {
    let cat = sample();
    assert_eq!(
        cover(&cat, "pro/Studio").as_deref(),
        Some("pro/Studio/first.mp4")
    );
}

#[test]
fn first_nonempty_child_supplies_cover_when_no_direct_file() {
    let cat = sample();
    assert_eq!(cover(&cat, "pro").as_deref(), Some("pro/Studio/first.mp4"));
}

#[test]
fn empty_children_are_hidden_but_remain_indexed() {
    let cat = sample();
    assert!(cat.nodes.contains_key("pro/Empty"));
    let paths: Vec<_> = cat
        .list("pro")
        .unwrap()
        .dirs
        .into_iter()
        .map(|d| d.rel)
        .collect();
    assert_eq!(paths, ["pro/Studio", "pro/Zed"]);
}

#[test]
fn listing_reports_direct_files_only() {
    let cat = sample();
    let paths: Vec<_> = cat
        .list("pro/Studio")
        .unwrap()
        .files
        .into_iter()
        .map(|f| f.rel)
        .collect();
    assert_eq!(paths, ["pro/Studio/first.mp4", "pro/Studio/second.png"]);
}

#[test]
fn listing_copies_file_size_and_kind() {
    let cat = sample();
    let files = cat.list("pro/Studio").unwrap().files;
    assert_eq!(files[0].size, 20);
    assert_eq!(files[0].kind, Kind::Video);
    assert_eq!(files[1].size, 30);
    assert_eq!(files[1].kind, Kind::Photo);
}

#[test]
fn listing_directory_metadata_matches_summary() {
    let cat = sample();
    let studio = cat
        .list("pro")
        .unwrap()
        .dirs
        .into_iter()
        .find(|d| d.name == "Studio")
        .unwrap();
    assert_eq!(studio.count, 3);
    assert_eq!(
        studio.cover,
        Some(CardThumb::File("pro/Studio/first.mp4".into()))
    );
}

#[test]
fn missing_child_is_not_exposed_by_listing() {
    let cat = catalogue(&[("pro", &[], &["pro/missing"])]);
    assert!(cat.list("pro").unwrap().dirs.is_empty());
    assert_eq!(cat.stats("pro").items, 0);
}

#[test]
fn recompute_is_idempotent() {
    let mut cat = sample();
    let before = (cat.nodes["pro"].count, cat.nodes["pro"].cover.clone());
    for _ in 0..10 {
        cat.recompute("pro");
    }
    assert_eq!(
        (cat.nodes["pro"].count, cat.nodes["pro"].cover.clone()),
        before
    );
    assert_invariants(&cat);
}

#[test]
fn recompute_missing_node_is_noop() {
    let mut cat = sample();
    let size = cat.nodes.len();
    cat.recompute("missing");
    assert_eq!(cat.nodes.len(), size);
}

#[test]
fn extension_classification_is_case_insensitive() {
    for ext in ["JPG", "jpeg", "PNG", "webp", "GIF", "AVIF", "bmp"] {
        assert_eq!(
            Kind::from_path(Path::new(&format!("a.{ext}"))),
            Some(Kind::Photo)
        );
    }
    for ext in [
        "MP4", "m4v", "WEBM", "mkv", "MOV", "avi", "WMV", "mpg", "mpeg",
    ] {
        assert_eq!(
            Kind::from_path(Path::new(&format!("a.{ext}"))),
            Some(Kind::Video)
        );
    }
    for name in ["a", "a.txt", "a.mp3", "a.mp4.bak"] {
        assert_eq!(Kind::from_path(Path::new(name)), None);
    }
}

#[test]
fn unicode_and_case_distinct_filenames_remain_distinct() {
    let cat = catalogue(&[("pro", &[("pro/Été.JPG", 1), ("pro/été.jpg", 2)], &[])]);
    let files = cat.list("pro").unwrap().files;
    assert_eq!(files.len(), 2);
    assert_ne!(files[0].rel, files[1].rel);
}

#[test]
fn replacing_leaf_updates_ancestors_and_cover() {
    let mut cat = sample();
    let replacement = tree(&[(
        "pro/Studio/Set",
        &[
            ("pro/Studio/Set/new.mp4", 2),
            ("pro/Studio/Set/other.mp4", 3),
        ],
        &[],
    )]);
    cat.replace("pro/Studio/Set", replacement);
    assert_eq!(cat.nodes["pro/Studio"].count, 4);
    assert_eq!(cat.nodes["pro"].count, 5);
    assert_eq!(cat.nodes[""].count, 6);
    assert_eq!(
        cover(&cat, "pro/Studio").as_deref(),
        Some("pro/Studio/first.mp4")
    );
    assert!(
        !cat.list("pro/Studio/Set")
            .unwrap()
            .files
            .iter()
            .any(|f| f.name == "third.mkv")
    );
    assert_invariants(&cat);
}

#[test]
fn replacing_parent_removes_old_descendants() {
    let mut cat = sample();
    cat.replace(
        "pro/Studio",
        tree(&[("pro/Studio", &[("pro/Studio/replacement.mp4", 8)], &[])]),
    );
    assert!(!cat.nodes.contains_key("pro/Studio/Set"));
    assert_eq!(cat.nodes["pro/Studio"].count, 1);
    assert_eq!(cat.nodes["pro"].count, 2);
    assert_eq!(cat.nodes[""].count, 3);
    assert_invariants(&cat);
}

#[test]
fn replacing_subtree_does_not_remove_prefix_sibling() {
    let mut cat = catalogue(&[
        ("", &[], &["pro"]),
        ("pro", &[], &["pro/a", "pro/ab"]),
        ("pro/a", &[("pro/a/one.mp4", 1)], &[]),
        ("pro/ab", &[("pro/ab/two.mp4", 2)], &[]),
    ]);
    cat.replace("pro/a", tree(&[("pro/a", &[], &[])]));
    assert!(cat.nodes.contains_key("pro/ab"));
    assert_eq!(cat.nodes["pro"].count, 1);
    assert_invariants(&cat);
}

#[test]
fn replacing_subtree_with_empty_directory_hides_group() {
    let mut cat = sample();
    cat.replace("pro/Zed", tree(&[("pro/Zed", &[], &[])]));
    assert_eq!(cat.stats("pro").groups, 1);
    assert_eq!(cat.stats("pro").items, 3);
    assert_invariants(&cat);
}

#[test]
fn replacing_direct_file_updates_cover_and_size() {
    let mut cat = sample();
    cat.replace(
        "pro/Studio",
        tree(&[
            (
                "pro/Studio",
                &[("pro/Studio/second.png", 999)],
                &["pro/Studio/Set"],
            ),
            ("pro/Studio/Set", &[("pro/Studio/Set/third.mkv", 40)], &[]),
        ]),
    );
    assert_eq!(
        cover(&cat, "pro/Studio").as_deref(),
        Some("pro/Studio/second.png")
    );
    assert_eq!(cat.list("pro/Studio").unwrap().files[0].size, 999);
    assert_invariants(&cat);
}

#[test]
fn replacing_root_replaces_entire_snapshot() {
    let mut cat = sample();
    cat.replace(
        "",
        tree(&[("", &[], &["pro"]), ("pro", &[("pro/only.mp4", 1)], &[])]),
    );
    assert_eq!(cat.nodes.len(), 2);
    assert_eq!(cat.stats("pro").items, 1);
    assert!(cat.list("amateur").is_none());
    assert_invariants(&cat);
}

#[test]
fn replacing_subtree_does_not_change_unrelated_branch() {
    let mut cat = sample();
    let original = cat.list("amateur/Ada").unwrap().files;
    cat.replace("pro/Studio", tree(&[("pro/Studio", &[], &[])]));
    let after = cat.list("amateur/Ada").unwrap().files;
    assert_eq!(original.len(), after.len());
    assert_eq!(original[0].rel, after[0].rel);
    assert_eq!(original[0].size, after[0].size);
    assert_invariants(&cat);
}

#[test]
fn replacing_nested_cover_updates_parent_cover() {
    let mut cat = sample();
    cat.replace(
        "pro/Studio",
        tree(&[
            ("pro/Studio", &[], &["pro/Studio/Set"]),
            ("pro/Studio/Set", &[("pro/Studio/Set/new.webm", 1)], &[]),
        ]),
    );
    assert_eq!(
        cover(&cat, "pro/Studio").as_deref(),
        Some("pro/Studio/Set/new.webm")
    );
    assert_eq!(
        cover(&cat, "pro").as_deref(),
        Some("pro/Studio/Set/new.webm")
    );
    assert_invariants(&cat);
}

#[test]
fn coalescing_deduplicates_and_subsumes_descendants() {
    let dirty = HashSet::from([
        "pro/Studio".to_owned(),
        "pro/Studio/Set".to_owned(),
        "pro/Studio/Set/Sub".to_owned(),
        "pro/Studio".to_owned(),
    ]);
    assert_eq!(coalesce(dirty), ["pro/Studio"]);
}

#[test]
fn coalescing_preserves_unrelated_paths() {
    let dirty = HashSet::from(["pro/a".into(), "pro/ab".into(), "amateur/Ada".into()]);
    assert_eq!(coalesce(dirty), ["amateur/Ada", "pro/a", "pro/ab"]);
}

#[test]
fn coalescing_root_subsumes_everything() {
    assert_eq!(
        coalesce(HashSet::from([
            String::new(),
            "pro".into(),
            "amateur/Ada".into()
        ])),
        [""]
    );
}

#[test]
fn coalescing_empty_set_produces_no_scans() {
    assert!(coalesce(HashSet::new()).is_empty());
}

#[test]
fn relative_paths_reject_hidden_and_parent_components() {
    assert_eq!(relative(Path::new("pro/Studio")), Some("pro/Studio".into()));
    assert_eq!(relative(Path::new("")), Some(String::new()));
    assert_eq!(relative(Path::new("pro/.private")), None);
    assert_eq!(relative(Path::new("../pro")), None);
    assert_eq!(relative(Path::new("/absolute")), None);
}

fn event(paths: &[&str]) -> Message {
    Message::Event(
        Event::new(notify::EventKind::Create(CreateKind::File))
            .add_path(PathBuf::from(paths[0]))
            .add_path(PathBuf::from(paths.get(1).copied().unwrap_or(paths[0]))),
    )
}

#[test]
fn event_marks_parent_directory_dirty() {
    let root = Path::new("/media");
    let mut dirty = HashSet::new();
    let mut full = false;
    collect(
        event(&["/media/pro/Studio/new.mp4"]),
        root,
        &mut dirty,
        &mut full,
    );
    assert_eq!(dirty, HashSet::from(["pro/Studio".into()]));
    assert!(!full);
}

#[test]
fn rename_event_marks_both_parents() {
    let root = Path::new("/media");
    let mut dirty = HashSet::new();
    let mut full = false;
    collect(
        event(&["/media/pro/old.mp4", "/media/amateur/new.mp4"]),
        root,
        &mut dirty,
        &mut full,
    );
    assert_eq!(dirty, HashSet::from(["pro".into(), "amateur".into()]));
    assert!(!full);
}

#[test]
fn events_outside_root_are_ignored() {
    let mut dirty = HashSet::new();
    let mut full = false;
    collect(
        event(&["/elsewhere/file.mp4"]),
        Path::new("/media"),
        &mut dirty,
        &mut full,
    );
    assert!(dirty.is_empty());
    assert!(!full);
}

#[test]
fn hidden_paths_are_not_marked_dirty() {
    let mut dirty = HashSet::new();
    let mut full = false;
    collect(
        event(&["/media/.hidden/file.mp4"]),
        Path::new("/media"),
        &mut dirty,
        &mut full,
    );
    assert!(dirty.is_empty());
}

#[test]
fn watcher_error_requests_full_reconciliation() {
    let mut dirty = HashSet::new();
    let mut full = false;
    collect(
        Message::WatchError("overflow".into()),
        Path::new("/media"),
        &mut dirty,
        &mut full,
    );
    assert!(full);
}

#[test]
fn event_without_paths_requests_full_reconciliation() {
    let mut dirty = HashSet::new();
    let mut full = false;
    collect(
        Message::Event(Event::new(notify::EventKind::Modify(ModifyKind::Any))),
        Path::new("/media"),
        &mut dirty,
        &mut full,
    );
    assert!(full);
}

#[test]
fn repeated_events_coalesce_to_one_scan_plan() {
    let mut dirty = HashSet::new();
    let mut full = false;
    for _ in 0..50 {
        collect(
            event(&["/media/pro/Studio/clip.mp4"]),
            Path::new("/media"),
            &mut dirty,
            &mut full,
        );
    }
    assert_eq!(coalesce(dirty), ["pro/Studio"]);
}

#[test]
fn removal_event_marks_parent_even_if_target_is_gone() {
    let mut dirty = HashSet::new();
    let mut full = false;
    collect(
        Message::Event(
            Event::new(notify::EventKind::Remove(RemoveKind::File))
                .add_path(PathBuf::from("/media/pro/deleted.mp4")),
        ),
        Path::new("/media"),
        &mut dirty,
        &mut full,
    );
    assert_eq!(dirty, HashSet::from(["pro".into()]));
}

#[test]
fn publication_replaces_entire_snapshot() {
    let shared = shared(SAMPLE);
    shared.apply(vec![(
        String::new(),
        tree(&[("", &[], &["pro"]), ("pro", &[], &[])]),
    )]);
    let cat = shared.read();
    assert_eq!(cat.stats("pro").items, 0);
    assert!(cat.list("amateur").is_none());
    assert_eq!(cat.files.len(), 0);
    assert_invariants(&cat);
}

#[test]
fn siblings_start_after_the_file_wrap_round_and_skip_nested_files() {
    let (sender, _rx) = mpsc::channel();
    let clock: Arc<dyn crate::clock::Clock> = Arc::new(crate::clock::SystemClock);
    let index = LibraryIndex {
        shared: Arc::new(shared(SAMPLE)),
        tasks: IndexTasks::new(&clock, || false),
        _sender: sender,
    };
    let names = |rel: &str, limit: usize| -> Vec<String> {
        index
            .siblings(rel, limit)
            .unwrap()
            .into_iter()
            .map(|f| f.name)
            .collect()
    };
    // Nested files are not siblings.
    assert_eq!(names("pro/Studio/first.mp4", 10), ["second.png"]);
    assert_eq!(names("pro/Studio/second.png", 10), ["first.mp4"]);
    assert!(names("pro/Studio/first.mp4", 0).is_empty());
    assert!(index.siblings("pro/Studio/absent.mp4", 10).is_none());
    assert_eq!(index.stats("pro").items, 4);
    assert_eq!(index.stats("pro").groups, 2);
    assert_eq!(index.files().len(), 5);
}

#[test]
fn metadata_and_date_added_updates_are_announced() {
    let (sender, _rx) = mpsc::channel();
    let clock: Arc<dyn crate::clock::Clock> = Arc::new(crate::clock::SystemClock);
    let index = LibraryIndex {
        shared: Arc::new(shared(SAMPLE)),
        tasks: IndexTasks::new(&clock, || false),
        _sender: sender,
    };
    let mut sub = index.shared.feed.subscribe_holding_ids();
    let first = index
        .with_files(|t| t.id_of("pro/Studio/first.mp4"))
        .unwrap();
    let second = index
        .with_files(|t| t.id_of("pro/Studio/second.png"))
        .unwrap();
    let update = |id, meta, added| RecordUpdate {
        id,
        meta,
        added,
        content: None,
    };
    let snapshot = Arc::new(crate::meta::model::Snapshot::default());
    // first.mp4 (added 20) is older than second.png (30); make it the newest.
    assert_eq!(
        index.update_records(vec![
            update(first, None, Some(100)),
            update(second, Some(MetaState::Ready(Arc::clone(&snapshot))), None),
            update(FileId(999), Some(MetaState::Pending), Some(1)),
        ]),
        2
    );
    assert_eq!(
        index.update_records(vec![
            update(first, Some(MetaState::Pending), Some(100)),
            update(
                second,
                Some(MetaState::Ready(Arc::new((*snapshot).clone()))),
                None
            ),
        ]),
        0,
        "unchanged values are not announced"
    );
    {
        let cat = index.shared.read();
        assert_eq!(cat.nodes["pro/Studio"].newest, Some(100));
        assert_eq!(cat.nodes["pro"].newest, Some(100));
        assert_eq!(cat.nodes["pro/Studio"].by_added.last(), Some(&first));
        assert!(cat.files.get(second).unwrap().meta.snapshot().is_some());
        assert_invariants(&cat);
    }
    assert_eq!(
        index.update_records(vec![update(second, Some(MetaState::Pending), None)]),
        1
    );
    let generations: Vec<_> = std::iter::from_fn(|| sub.try_recv())
        .map(|b| (b.generation, b.changes.to_vec()))
        .collect();
    assert_eq!(
        generations,
        [
            (2, vec![Change::Changed(first), Change::Changed(second)]),
            (3, vec![Change::Changed(second)])
        ]
    );
}

#[test]
fn readers_see_only_complete_snapshots() {
    let shared = Arc::new(shared(SAMPLE));
    let ready = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let shared = Arc::clone(&shared);
        let ready = Arc::clone(&ready);
        handles.push(thread::spawn(move || {
            ready.wait();
            for _ in 0..500 {
                let cat = shared.read();
                let count = cat.stats("pro").items;
                assert!(count == 4 || count == 1);
                assert_invariants(&cat);
            }
        }));
    }
    ready.wait();
    for i in 0..100 {
        let next = if i % 2 == 0 { ONLY } else { SAMPLE };
        shared.apply(vec![(String::new(), tree(next))]);
    }
    for handle in handles {
        handle.join().unwrap();
    }
}

#[test]
fn root_event_requests_reconciliation() {
    let mut dirty = HashSet::new();
    let mut full = false;
    collect(
        Message::Event(
            Event::new(notify::EventKind::Modify(ModifyKind::Any))
                .add_path(PathBuf::from("/media")),
        ),
        Path::new("/media"),
        &mut dirty,
        &mut full,
    );
    assert!(full);
    assert!(dirty.is_empty());
}

#[test]
fn root_child_event_refreshes_root() {
    let mut dirty = HashSet::new();
    let mut full = false;
    collect(
        event(&["/media/pro"]),
        Path::new("/media"),
        &mut dirty,
        &mut full,
    );
    assert_eq!(dirty, HashSet::from([String::new()]));
    assert!(!full);
}

#[test]
fn media_access_events_do_not_trigger_rescans() {
    let mut dirty = HashSet::new();
    let mut full = false;
    let event = Event::new(notify::EventKind::Access(notify::event::AccessKind::Any))
        .add_path(PathBuf::from("/media/pro/Studio/video.mp4"));
    collect(
        Message::Event(event),
        Path::new("/media"),
        &mut dirty,
        &mut full,
    );
    assert!(dirty.is_empty());
    assert!(!full);
}

// ---------------------------------------------------------------- model tests

mod model {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    const DIRS: [&str; 7] = [
        "",
        "pro",
        "pro/A",
        "pro/A/x",
        "pro/B",
        "amateur",
        "amateur/C",
    ];
    const NAMES: [&str; 6] = [
        "a 1.mp4",
        "a 10.mp4",
        "A 2.jpg",
        "b.mkv",
        "Été.png",
        "z.webm",
    ];

    #[derive(Clone, Debug)]
    enum Op {
        Add(usize, usize, u64),
        Remove(usize),
        Rename(usize, usize, usize),
        Edit(usize, u64),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (0..DIRS.len(), 0..NAMES.len(), 0..4u64).prop_map(|(d, n, s)| Op::Add(d, n, s)),
            any::<usize>().prop_map(Op::Remove),
            (any::<usize>(), 0..DIRS.len(), 0..NAMES.len())
                .prop_map(|(i, d, n)| Op::Rename(i, d, n)),
            (any::<usize>(), 0..4u64).prop_map(|(i, s)| Op::Edit(i, s)),
        ]
    }

    /// Date added from the path (first seen never changes on edits), with ties.
    struct ByPath;

    impl AddedSource for ByPath {
        fn added(&self, file: &ScannedFile) -> i64 {
            i64::try_from(file.rel.len() % 5).unwrap()
        }
    }

    fn replace(cat: &mut Catalogue, rel: &str, tree: ScanTree) -> Vec<Change> {
        cat.replace_subtree(rel, tree, &ByPath, 1)
    }

    fn join(dir: &str, name: &str) -> String {
        if dir.is_empty() {
            name.to_owned()
        } else {
            format!("{dir}/{name}")
        }
    }

    /// The scan of `rel`'s subtree for a library holding `files`.
    fn scan_model(files: &BTreeMap<String, u64>, rel: &str) -> ScanTree {
        let mut tree = ScanTree::default();
        for dir in DIRS.iter().filter(|d| within(d, rel)) {
            let children = DIRS
                .iter()
                .filter(|c| !c.is_empty() && parent_of(c) == *dir && **c != *dir)
                .map(|c| (*c).to_owned())
                .collect();
            let files = files
                .iter()
                .filter(|(f, _)| parent_of(f) == *dir)
                .map(|(f, size)| scanned(f, *size))
                .collect();
            tree.nodes.insert(
                (*dir).to_owned(),
                ScanNode {
                    files,
                    children,
                    cover: None,
                },
            );
        }
        tree
    }

    type View = BTreeMap<
        String,
        (
            Vec<String>,
            Vec<i64>,
            Vec<u64>,
            usize,
            Option<String>,
            Option<i64>,
            u64,
        ),
    >;

    /// Everything observable about a catalogue, without ids.
    fn view(cat: &Catalogue) -> View {
        let rel = |id: &FileId| cat.files.get(*id).unwrap().rel.to_string();
        let rec = |id: &FileId| cat.files.get(*id).unwrap();
        cat.nodes
            .iter()
            .map(|(path, n)| {
                (
                    path.clone(),
                    (
                        n.by_name.iter().map(rel).collect(),
                        n.by_added.iter().map(|id| rec(id).added).collect(),
                        n.by_size.iter().map(|id| rec(id).size).collect(),
                        n.count,
                        n.cover.as_ref().and_then(|c| cover_rel(cat, c)),
                        n.newest,
                        n.total,
                    ),
                )
            })
            .collect()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn incremental_updates_match_a_rebuild(ops in prop::collection::vec(op(), 1..40)) {
            let mut files: BTreeMap<String, u64> = BTreeMap::new();
            let mut cat = Catalogue::default();
            replace(&mut cat, "", scan_model(&files, ""));
            for op in ops {
                let before: BTreeMap<String, FileId> = files
                    .keys()
                    .map(|f| (f.clone(), cat.files.id_of(f).unwrap()))
                    .collect();
                let nth = |files: &BTreeMap<String, u64>, i: usize| {
                    (!files.is_empty()).then(|| files.keys().nth(i % files.len()).unwrap().clone())
                };
                let mut dirty = Vec::new();
                match op {
                    Op::Add(d, n, size) => {
                        let rel = join(DIRS[d], NAMES[n]);
                        dirty.push(DIRS[d].to_owned());
                        files.insert(rel, size);
                    }
                    Op::Remove(i) => if let Some(rel) = nth(&files, i) {
                        dirty.push(parent_of(&rel).to_owned());
                        files.remove(&rel);
                    },
                    Op::Rename(i, d, n) => if let Some(rel) = nth(&files, i) {
                        let size = files.remove(&rel).unwrap();
                        dirty.push(parent_of(&rel).to_owned());
                        dirty.push(DIRS[d].to_owned());
                        files.insert(join(DIRS[d], NAMES[n]), size);
                    },
                    Op::Edit(i, size) => if let Some(rel) = nth(&files, i) {
                        dirty.push(parent_of(&rel).to_owned());
                        files.insert(rel, size);
                    },
                }
                let mut changes = Vec::new();
                for dir in coalesce(dirty.into_iter().collect()) {
                    changes.extend(replace(&mut cat, &dir, scan_model(&files, &dir)));
                }
                assert_invariants(&cat);

                let mut rebuilt = Catalogue::default();
                replace(&mut rebuilt, "", scan_model(&files, ""));
                prop_assert_eq!(view(&cat), view(&rebuilt));

                // Surviving paths keep their ids; the feed names exactly the difference.
                for (rel, id) in &before {
                    if files.contains_key(rel) {
                        prop_assert_eq!(cat.files.id_of(rel), Some(*id));
                    } else {
                        prop_assert!(changes.contains(&Change::Removed(*id)));
                    }
                }
                for rel in files.keys().filter(|f| !before.contains_key(*f)) {
                    prop_assert!(changes.contains(&Change::Added(cat.files.id_of(rel).unwrap())));
                }
                let announced = changes.iter().filter(|c| !matches!(c, Change::Changed(_))).count();
                let expected = before.keys().filter(|f| !files.contains_key(*f)).count()
                    + files.keys().filter(|f| !before.contains_key(*f)).count();
                prop_assert_eq!(announced, expected);
            }
        }
    }
}

// ---------------------------------------------------------------- paging

mod paging {
    use super::*;
    use crate::meta::model::Snapshot;
    use proptest::prelude::*;
    use std::cmp::Ordering;

    fn order(sort: SortBy, dir: Direction, folders: FolderPlacement) -> Order {
        Order { sort, dir, folders }
    }

    fn label(item: &Item) -> String {
        match item {
            Item::Dir(d) => format!("{}/", d.rel),
            Item::File(f) => f.rel.clone(),
        }
    }

    /// Every page of `rel` from the start, concatenated.
    fn walk(
        cat: &Catalogue,
        rel: &str,
        order: Order,
        kind: Option<Kind>,
        limit: usize,
    ) -> Vec<String> {
        let mut out = Vec::new();
        let mut after = None;
        loop {
            let page = cat
                .page(
                    rel,
                    &PageRequest {
                        order,
                        kind,
                        after,
                        limit,
                    },
                )
                .unwrap();
            assert!(page.items.len() <= limit);
            out.extend(page.items.iter().map(label));
            let Some(next) = page.next else { return out };
            // Through the wire format, as a browser would send it.
            after = Some(Cursor::decode(&next.encode(), order).unwrap().position);
        }
    }

    fn release(cat: &mut Catalogue, rel: &str, date: &str) {
        let id = cat.files.id_of(rel).unwrap();
        let mut snapshot = Snapshot::default();
        snapshot.metadata.date = Some(date.to_owned());
        cat.files.get_mut(id).unwrap().meta = MetaState::Ready(Arc::new(snapshot));
    }

    #[test]
    fn release_date_puts_undated_last_in_both_directions() {
        // Date added = size (SizeAsAdded).
        let mut cat = catalogue(&[(
            "pro",
            &[
                ("pro/old.mp4", 1),
                ("pro/new.mp4", 2),
                ("pro/y2020.mp4", 3),
                ("pro/m2021.mp4", 4),
                ("pro/d2021.mp4", 5),
            ],
            &[],
        )]);
        release(&mut cat, "pro/y2020.mp4", "2020");
        release(&mut cat, "pro/m2021.mp4", "2021-03");
        release(&mut cat, "pro/d2021.mp4", "2021-03-04");
        let f = FolderPlacement::First;
        assert_eq!(
            walk(
                &cat,
                "pro",
                order(SortBy::Released, Direction::Desc, f),
                None,
                2
            ),
            [
                "pro/d2021.mp4",
                "pro/m2021.mp4",
                "pro/y2020.mp4",
                "pro/new.mp4",
                "pro/old.mp4"
            ]
        );
        assert_eq!(
            walk(
                &cat,
                "pro",
                order(SortBy::Released, Direction::Asc, f),
                None,
                2
            ),
            [
                "pro/y2020.mp4",
                "pro/m2021.mp4",
                "pro/d2021.mp4",
                "pro/new.mp4",
                "pro/old.mp4"
            ]
        );
    }

    #[test]
    fn folders_use_newest_and_total_and_placement() {
        let cat = sample();
        let names = |o| walk(&cat, "pro/Studio", o, None, 1);
        // Set holds third.mkv (40, added 40), the newest and largest thing here.
        assert_eq!(
            names(order(
                SortBy::Added,
                Direction::Desc,
                FolderPlacement::Mixed
            )),
            [
                "pro/Studio/Set/",
                "pro/Studio/second.png",
                "pro/Studio/first.mp4"
            ]
        );
        assert_eq!(
            names(order(SortBy::Size, Direction::Asc, FolderPlacement::Mixed)),
            [
                "pro/Studio/first.mp4",
                "pro/Studio/second.png",
                "pro/Studio/Set/"
            ]
        );
        assert_eq!(
            names(order(SortBy::Name, Direction::Asc, FolderPlacement::Last)),
            [
                "pro/Studio/first.mp4",
                "pro/Studio/second.png",
                "pro/Studio/Set/"
            ]
        );
        assert_eq!(
            names(order(SortBy::Name, Direction::Desc, FolderPlacement::First)),
            [
                "pro/Studio/Set/",
                "pro/Studio/second.png",
                "pro/Studio/first.mp4"
            ]
        );
        // Empty folders are never listed; counts describe the whole folder.
        let page = cat
            .page(
                "pro",
                &PageRequest {
                    order: Order::default(),
                    kind: Some(Kind::Photo),
                    after: None,
                    limit: 10,
                },
            )
            .unwrap();
        assert_eq!((page.dirs, page.videos, page.photos), (2, 0, 0));
        assert_eq!(
            page.items.iter().map(label).collect::<Vec<_>>(),
            ["pro/Studio/", "pro/Zed/"]
        );
        assert!(
            cat.page(
                "pro/missing",
                &PageRequest {
                    order: Order::default(),
                    kind: None,
                    after: None,
                    limit: 1
                }
            )
            .is_none()
        );
    }

    fn any_order() -> impl Strategy<Value = Order> {
        (
            prop::sample::select(<SortBy as strum::VariantArray>::VARIANTS.to_vec()),
            prop::sample::select(vec![Direction::Asc, Direction::Desc]),
            prop::sample::select(FolderPlacement::ALL.to_vec()),
        )
            .prop_map(|(sort, dir, folders)| Order { sort, dir, folders })
    }

    fn any_position() -> impl Strategy<Value = Position> {
        (
            0..2u8,
            prop::collection::vec(any::<u8>(), 0..40),
            prop_oneof![
                any::<u32>().prop_map(|i| Tie::File(FileId(i))),
                "[^/]{0,20}".prop_map(|s| Tie::Dir(s.into())),
            ],
        )
            .prop_map(|(group, key, tie)| Position { group, key, tie })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn cursors_round_trip_and_bind_to_their_order(o in any_order(), other in any_order(), p in any_position()) {
            let encoded = Cursor { order: o, position: p.clone() }.encode();
            prop_assert!(encoded.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
            let decoded = Cursor::decode(&encoded, o).unwrap();
            prop_assert_eq!(decoded.position, p);
            prop_assert_eq!(Cursor::decode(&encoded, other).is_ok(), o == other);
        }

        #[test]
        fn garbage_cursors_never_panic(s in "\\PC{0,64}", o in any_order()) {
            let _ = Cursor::decode(&s, o);
        }

        /// Paging in any order equals sorting everything at once, and pages
        /// taken while files come and go never repeat an item or skip one
        /// that was there throughout.
        #[test]
        fn pages_match_a_full_sort_and_survive_changes(
            sizes in prop::collection::vec(0..6u64, 0..30),
            dated in prop::collection::vec(prop::option::of(0..4u8), 30),
            o in any_order(),
            kind in prop::option::of(prop::sample::select(vec![Kind::Video, Kind::Photo])),
            limit in 1..7usize,
            churn in prop::collection::vec((any::<bool>(), 0..40usize, 0..6u64), 0..10),
        ) {
            let ext = ["mp4", "jpg"];
            let files: Vec<(String, u64)> = sizes
                .iter()
                .enumerate()
                .map(|(i, s)| (format!("pro/f {i}.{}", ext[i % 2]), *s))
                .collect();
            let file_refs: Vec<(&str, u64)> = files.iter().map(|(r, s)| (r.as_str(), *s)).collect();
            let entries: Vec<Entry<'_>> = vec![
                ("pro", &file_refs, &["pro/D1", "pro/d2", "pro/e"]),
                ("pro/D1", &[("pro/D1/x.mp4", 3)], &[]),
                ("pro/d2", &[("pro/d2/y.mp4", 3), ("pro/d2/z.jpg", 1)], &[]),
                ("pro/e", &[], &[]),
            ];
            let mut cat = catalogue(&entries);
            for (i, (rel, _)) in files.iter().enumerate() {
                if let Some(Some(y)) = dated.get(i) {
                    release(&mut cat, rel, &format!("20{y}0"));
                }
            }

            // Reference: every item's position, sorted with the order itself.
            let node = &cat.nodes["pro"];
            let mut reference: Vec<(Position, String)> = node
                .by_name
                .iter()
                .map(|id| (page::file_position(o.sort, *id, cat.files.get(*id).unwrap()), *id))
                .filter(|(_, id)| kind.is_none_or(|k| cat.files.get(*id).unwrap().kind == k))
                .map(|(p, id)| (p, cat.files.get(id).unwrap().rel.to_string()))
                .collect();
            for c in ["pro/D1", "pro/d2"] {
                reference.push((page::dir_position(o.sort, last_segment(c), &cat.nodes[c]), format!("{c}/")));
            }
            reference.sort_by(|a, b| o.cmp(&a.0, &b.0));
            for w in reference.windows(2) {
                prop_assert_eq!(o.cmp(&w[0].0, &w[1].0), Ordering::Less, "order is total");
            }
            let expected: Vec<String> = reference.into_iter().map(|(_, l)| l).collect();
            prop_assert_eq!(walk(&cat, "pro", o, kind, limit), expected.clone());

            // Now page with churn between pages.
            let mut live: BTreeMap<String, u64> = files.iter().cloned().collect();
            let survivors: HashSet<String> = files
                .iter()
                .enumerate()
                .filter(|(i, _)| !churn.iter().any(|(add, j, _)| !add && j % 40 == *i))
                .map(|(_, (r, _))| r.clone())
                .collect();
            let mut seen = Vec::new();
            let mut after = None;
            // Added names are unique, so no item changes its key mid-walk
            // (an item that does may move past the cursor and show twice).
            let mut churn = churn.into_iter().enumerate();
            loop {
                let page = cat.page("pro", &PageRequest { order: o, kind, after, limit }).unwrap();
                seen.extend(page.items.iter().map(label));
                let Some(next) = page.next else { break };
                after = Some(next.position);
                if let Some((step, (add, j, size))) = churn.next() {
                    if add {
                        live.insert(format!("pro/new {step}.mp4"), size);
                    } else if let Some((rel, _)) = files.get(j % 40) {
                        live.remove(rel);
                    }
                    let refs: Vec<(&str, u64)> = live.iter().map(|(r, s)| (r.as_str(), *s)).collect();
                    let entries = [("pro", &refs[..], &["pro/D1", "pro/d2", "pro/e"][..])];
                    // Only the folder itself is rescanned; subfolders keep their nodes.
                    let mut t = tree(&entries);
                    for sub in ["pro/D1", "pro/d2", "pro/e"] {
                        t.nodes.insert(sub.into(), ScanNode {
                            files: cat.files_in(sub).unwrap().iter().map(|f| scanned(&f.rel, f.size)).collect(),
                            children: Vec::new(),
                            cover: None,
                        });
                    }
                    cat.replace("pro", t);
                }
            }
            let unique: HashSet<&String> = seen.iter().collect();
            prop_assert_eq!(unique.len(), seen.len(), "repeated item");
            for rel in &survivors {
                let wanted = kind.is_none_or(|k| Kind::from_path(Path::new(rel)) == Some(k));
                prop_assert_eq!(seen.contains(rel), wanted, "{} skipped", rel);
            }
        }
    }

    use std::collections::BTreeMap;
}

/// Remembers every call it gets, as (source, one line per update).
#[derive(Default)]
struct Recorder(parking_lot::Mutex<Vec<(Source, Vec<String>)>>);

impl Follower for Recorder {
    fn apply(&self, source: Source, updates: Vec<Update>) {
        let lines = updates
            .into_iter()
            .map(|u| match u {
                Update::Seen(_, r) => format!("seen {}", r.rel),
                Update::Touched(_, r) => format!("touched {}", r.rel),
                Update::Gone(_, rel) => format!("gone {rel}"),
            })
            .collect();
        self.0.lock().push((source, lines));
    }
}

impl Recorder {
    /// Waits for call number `n` (from 0) and returns it.
    fn call(&self, n: usize) -> (Source, Vec<String>) {
        for _ in 0..500 {
            if let Some(c) = self.0.lock().get(n) {
                return c.clone();
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("call {n} never came: {:?}", self.0.lock());
    }
}

fn index_of(shared: Shared) -> LibraryIndex {
    let (sender, _rx) = mpsc::channel();
    let clock: Arc<dyn crate::clock::Clock> = Arc::new(crate::clock::SystemClock);
    LibraryIndex {
        shared: Arc::new(shared),
        tasks: IndexTasks::new(&clock, || false),
        _sender: sender,
    }
}

#[test]
fn followers_get_the_table_then_changes_removals_first() {
    let index = index_of(shared(SAMPLE));
    let rec = Arc::new(Recorder::default());
    let replay = index.follow("test-follower", &rec).unwrap();
    let (source, mut first) = rec.call(0);
    first.sort();
    assert_eq!(source, Source::Startup);
    assert_eq!(
        first,
        [
            "seen amateur/Ada/pic.JPG",
            "seen pro/Studio/Set/third.mkv",
            "seen pro/Studio/first.mp4",
            "seen pro/Studio/second.png",
            "seen pro/Zed/last.webm",
        ]
    );
    // A move, then metadata arriving for a file: one is new on disk, the
    // other only touched.
    index.shared.apply(vec![(
        "pro/Zed".into(),
        tree(&[("pro/Zed", &[("pro/Zed/moved.webm", 50)], &[])]),
    )]);
    assert_eq!(
        rec.call(1),
        (
            Source::Changes,
            vec![
                "gone pro/Zed/last.webm".into(),
                "seen pro/Zed/moved.webm".into()
            ]
        )
    );
    let id = index
        .with_files(|t| t.id_of("pro/Studio/first.mp4"))
        .unwrap();
    index.update_records(vec![RecordUpdate {
        id,
        meta: None,
        added: Some(1),
        content: None,
    }]);
    assert_eq!(
        rec.call(2),
        (Source::Changes, vec!["touched pro/Studio/first.mp4".into()])
    );
    assert!(replay.replay());
    let (source, all) = rec.call(3);
    assert_eq!((source, all.len()), (Source::Replay, 5));
}

#[test]
fn an_empty_catalogue_hands_over_nothing_until_files_appear() {
    let index = index_of(shared(&[("", &[], &["pro"]), ("pro", &[], &[])]));
    let rec = Arc::new(Recorder::default());
    let replay = index.follow("test-follower", &rec).unwrap();
    index.shared.apply(vec![(
        "pro".into(),
        tree(&[("pro", &[("pro/a.mp4", 1)], &[])]),
    )]);
    assert_eq!(
        rec.call(0),
        (Source::Changes, vec!["seen pro/a.mp4".into()])
    );
    // A replay is always answered, even by an empty table.
    index
        .shared
        .apply(vec![("pro".into(), tree(&[("pro", &[], &[])]))]);
    assert_eq!(rec.call(1).0, Source::Changes);
    assert!(replay.replay());
    assert_eq!(rec.call(2), (Source::Replay, vec![]));
    drop(index);
    thread::sleep(Duration::from_millis(50));
    assert!(!replay.replay(), "the thread stops with the catalogue");
}
