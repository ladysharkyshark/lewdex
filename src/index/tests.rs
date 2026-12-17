//! Deterministic, filesystem-free tests for catalogue and event-planning logic.
use super::*;
use notify::event::{CreateKind, ModifyKind, RemoveKind};
use std::sync::Barrier;

fn file(rel: &str, size: u64) -> FileEntry {
    FileEntry {
        name: rel.rsplit('/').next().unwrap().to_string(),
        rel: rel.to_string(),
        kind: Kind::from_path(Path::new(rel)).expect("test media extension"),
        size,
        stamp: None,
    }
}

fn node(files: &[(&str, u64)], children: &[&str]) -> Node {
    let mut node = Node {
        files: files.iter().map(|(rel, size)| file(rel, *size)).collect(),
        children: children.iter().map(|s| s.to_string()).collect(),
        ..Node::default()
    };
    node.sort_entries();
    node
}

/// A node's path, its files as `(name, size)`, and its child directory names.
type Entry<'a> = (&'a str, &'a [(&'a str, u64)], &'a [&'a str]);

/// The same bottom-up recomputation the scanner uses, without any I/O.
fn catalogue(entries: &[Entry<'_>]) -> Catalogue {
    let mut cat = Catalogue::default();
    for (path, files, children) in entries {
        cat.nodes.insert((*path).to_string(), node(files, children));
    }
    let mut paths: Vec<_> = cat.nodes.keys().cloned().collect();
    // The root has depth zero; non-root paths have one more component than slashes.
    // Recompute descendants before ancestors, regardless of HashMap iteration order.
    paths.sort_by_key(|p| {
        std::cmp::Reverse(if p.is_empty() {
            0
        } else {
            p.matches('/').count() + 1
        })
    });
    for path in paths {
        cat.recompute(&path);
    }
    cat
}

fn sample() -> Catalogue {
    catalogue(&[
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
    ])
}

fn assert_invariants(cat: &Catalogue) {
    for (path, n) in &cat.nodes {
        let mut expected = n.files.len();
        let mut cover = n.files.first().map(|f| f.rel.clone());
        for child in &n.children {
            let sub = cat.nodes.get(child).expect("referenced child exists");
            expected += sub.count;
            if cover.is_none() {
                cover = sub.cover.clone();
            }
            assert_eq!(child.rsplit_once('/').map_or("", |(p, _)| p), path);
        }
        assert_eq!(n.count, expected, "count for {path}");
        assert_eq!(n.cover, cover, "cover for {path}");
    }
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
    assert_eq!(cat.nodes["pro"].cover.as_deref(), Some("pro/a.mp4"));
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
    assert_eq!(cat.nodes["pro"].cover.as_deref(), Some("pro/Alpha/a.mp4"));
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
        cat.nodes["pro/Studio"].cover.as_deref(),
        Some("pro/Studio/first.mp4")
    );
}

#[test]
fn first_nonempty_child_supplies_cover_when_no_direct_file() {
    let cat = sample();
    assert_eq!(
        cat.nodes["pro"].cover.as_deref(),
        Some("pro/Studio/first.mp4")
    );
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
    assert_eq!(studio.cover.as_deref(), Some("pro/Studio/first.mp4"));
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
    let replacement = catalogue(&[(
        "pro/Studio/Set",
        &[
            ("pro/Studio/Set/new.mp4", 2),
            ("pro/Studio/Set/other.mp4", 3),
        ],
        &[],
    )]);
    cat.replace_subtree("pro/Studio/Set", replacement);
    assert_eq!(cat.nodes["pro/Studio"].count, 4);
    assert_eq!(cat.nodes["pro"].count, 5);
    assert_eq!(cat.nodes[""].count, 6);
    assert_eq!(
        cat.nodes["pro/Studio"].cover.as_deref(),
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
    cat.replace_subtree(
        "pro/Studio",
        catalogue(&[("pro/Studio", &[("pro/Studio/replacement.mp4", 8)], &[])]),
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
    cat.replace_subtree("pro/a", catalogue(&[("pro/a", &[], &[])]));
    assert!(cat.nodes.contains_key("pro/ab"));
    assert_eq!(cat.nodes["pro"].count, 1);
    assert_invariants(&cat);
}

#[test]
fn replacing_subtree_with_empty_directory_hides_group() {
    let mut cat = sample();
    cat.replace_subtree("pro/Zed", catalogue(&[("pro/Zed", &[], &[])]));
    assert_eq!(cat.stats("pro").groups, 1);
    assert_eq!(cat.stats("pro").items, 3);
    assert_invariants(&cat);
}

#[test]
fn replacing_direct_file_updates_cover_and_size() {
    let mut cat = sample();
    cat.replace_subtree(
        "pro/Studio",
        catalogue(&[
            (
                "pro/Studio",
                &[("pro/Studio/second.png", 999)],
                &["pro/Studio/Set"],
            ),
            ("pro/Studio/Set", &[("pro/Studio/Set/third.mkv", 40)], &[]),
        ]),
    );
    assert_eq!(
        cat.nodes["pro/Studio"].cover.as_deref(),
        Some("pro/Studio/second.png")
    );
    assert_eq!(cat.list("pro/Studio").unwrap().files[0].size, 999);
    assert_invariants(&cat);
}

#[test]
fn replacing_root_replaces_entire_snapshot() {
    let mut cat = sample();
    cat.replace_subtree(
        "",
        catalogue(&[("", &[], &["pro"]), ("pro", &[("pro/only.mp4", 1)], &[])]),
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
    cat.replace_subtree("pro/Studio", catalogue(&[("pro/Studio", &[], &[])]));
    let after = cat.list("amateur/Ada").unwrap().files;
    assert_eq!(original.len(), after.len());
    assert_eq!(original[0].rel, after[0].rel);
    assert_eq!(original[0].size, after[0].size);
    assert_invariants(&cat);
}

#[test]
fn replacing_nested_cover_updates_parent_cover() {
    let mut cat = sample();
    cat.replace_subtree(
        "pro/Studio",
        catalogue(&[
            ("pro/Studio", &[], &["pro/Studio/Set"]),
            ("pro/Studio/Set", &[("pro/Studio/Set/new.webm", 1)], &[]),
        ]),
    );
    assert_eq!(
        cat.nodes["pro/Studio"].cover.as_deref(),
        Some("pro/Studio/Set/new.webm")
    );
    assert_eq!(
        cat.nodes["pro"].cover.as_deref(),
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
    let shared = RwLock::new(sample());
    publish(
        &shared,
        catalogue(&[("", &[], &["pro"]), ("pro", &[], &[])]),
    );
    let cat = shared.read().unwrap();
    assert_eq!(cat.stats("pro").items, 0);
    assert!(cat.list("amateur").is_none());
    assert_invariants(&cat);
}

#[test]
fn indexed_siblings_are_sorted_and_do_not_include_nested_files() {
    let (tx, _rx) = mpsc::channel();
    let clock: Arc<dyn crate::clock::Clock> = Arc::new(crate::clock::SystemClock);
    let index = LibraryIndex {
        catalogue: Arc::new(RwLock::new(sample())),
        tasks: IndexTasks::new(&clock, || false),
        _sender: tx,
    };
    let siblings = index.siblings("pro/Studio").unwrap();
    assert_eq!(
        siblings.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
        ["first.mp4", "second.png"]
    );
    assert!(index.siblings("pro/absent").is_none());
    assert!(index.siblings("pro/Empty").unwrap().is_empty());
    assert_eq!(index.stats("pro").items, 4);
    assert_eq!(index.list("pro").unwrap().dirs.len(), 2);
}

#[test]
fn readers_see_only_complete_snapshots() {
    let shared = Arc::new(RwLock::new(sample()));
    let ready = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let shared = Arc::clone(&shared);
        let ready = Arc::clone(&ready);
        handles.push(thread::spawn(move || {
            ready.wait();
            for _ in 0..500 {
                let cat = shared.read().unwrap();
                let count = cat.stats("pro").items;
                assert!(count == 4 || count == 1);
                assert_invariants(&cat);
            }
        }));
    }
    ready.wait();
    for i in 0..100 {
        let next = if i % 2 == 0 {
            catalogue(&[("", &[], &["pro"]), ("pro", &[("pro/only.mp4", 1)], &[])])
        } else {
            sample()
        };
        publish(&shared, next);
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
