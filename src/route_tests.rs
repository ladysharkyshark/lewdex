//! HTTP-level tests: the real router, driven with `oneshot` against a
//! temporary library of placeholder files.
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use tower::ServiceExt;

use crate::testutil::have_ffmpeg;

use super::{AppState, Library, MetaStore, Policy, Thumbs, router, task_registry, views};
use crate::mediaid::{
    store::IdStore,
    worker::{FsHasher, MediaIds},
};
use crate::security::AllowedHosts;

mod access;
mod api;
mod files;
mod for_you;
mod guards;
mod limits;
mod media;
mod media_ids;
mod recommend;
mod sidecars;
mod user_data;
use crate::{
    clock::{Clock, SystemClock},
    meta::worker::{FileList, FsReader, MetadataWorker},
    search::live::SearchService,
    tasks::{TaskRegistry, Triggerable},
};

struct TestApp {
    _dir: tempfile::TempDir,
    _state: statedir::StateDir,
    media: PathBuf,
    state: AppState,
    registry: Arc<TaskRegistry>,
    search: Arc<SearchService>,
    /// Who every request comes from, unless it carries its own
    /// `AssumeIdentity`. An admin by default; `None` sends requests as they
    /// are, so their session cookie decides.
    identity: Option<vaultauth::Identity>,
}

fn write(root: &Path, rel: &str, len: usize) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, vec![0; len]).unwrap();
}

fn app(files: &[(String, usize)]) -> TestApp {
    app_with(files, crate::recommend::Config::default())
}

fn app_with(files: &[(String, usize)], rec_config: crate::recommend::Config) -> TestApp {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("media");
    let cache = dir.path().join("cache");
    for (rel, len) in files {
        write(&media, rel, *len);
    }
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let meta = Arc::new(MetaStore::new(&cache, Arc::clone(&clock)).unwrap());
    let lib = Arc::new(
        Library::with_metadata(
            media.clone(),
            &clock,
            meta.cache(),
            crate::index::ScanRules::default(),
        )
        .unwrap(),
    );
    let listing = Arc::clone(&lib);
    let files: FileList = Arc::new(move || {
        listing
            .files()
            .into_iter()
            .map(|(path, f)| (f.rel, path))
            .collect()
    });
    let metadata = Arc::new(
        MetadataWorker::start(
            Arc::clone(meta.cache()),
            Arc::new(FsReader),
            Arc::clone(&files),
        )
        .unwrap(),
    );
    lib.follow_metadata(&metadata).unwrap();
    let thumbs = Arc::new(Thumbs::new(cache.join("thumbs"), false).unwrap());
    let id_store = Arc::new(IdStore::open(&cache).unwrap());
    let features = Arc::new(
        super::start_features(
            &cache,
            &id_store,
            Arc::clone(&files),
            &thumbs,
            Arc::clone(&clock),
        )
        .unwrap(),
    );
    let media_ids = Arc::new(
        MediaIds::start_with_sink(
            id_store,
            Arc::new(FsHasher),
            files,
            Arc::clone(&clock),
            Some(Arc::<crate::similarity::worker::Features>::clone(&features)),
        )
        .unwrap(),
    );
    lib.follow_media_ids(&media_ids).unwrap();
    let state_dir = statedir::StateDir::open(dir.path().join("state")).unwrap();
    let user_data = super::open_user_data(&state_dir, 2).unwrap();
    let recommend = Arc::new(crate::recommend::Recommender::new(
        rec_config,
        Arc::<crate::similarity::store::FeatureStore>::clone(features.store()),
        Arc::<IdStore>::clone(media_ids.store()),
    ));
    recommend.follow(&lib).unwrap();
    let state = AppState {
        recommend,
        backfill: crate::thumb_jobs::backfill(Arc::clone(&clock), &lib, &meta, &thumbs),
        lib,
        thumbs,
        meta,
        metadata,
        media_ids,
        features,
        user_data,
        clock: Arc::clone(&clock),
        policy: Policy { editing: false },
        hosts: AllowedHosts::parse("vault.example"),
        auth: vaultauth::Auth::open(
            &state_dir,
            vaultauth::Config::default(),
            Arc::new(views::page),
        )
        .unwrap(),
        limiter: Arc::new(crate::limits::Limiter::new(
            crate::limits::Config::default(),
            Arc::new(crate::clock::TokioTicker::new()),
        )),
        // As a fresh install: new sections are for admins only.
        sections: crate::sections::Sections::open(
            state_dir.clone(),
            crate::sections::Visibility::Admins,
            &[crate::library::PRO, crate::library::AMATEUR],
        )
        .unwrap(),
    };
    let search = Arc::new(SearchService::new(clock));
    search.follow(&state.lib).unwrap();
    let registry = Arc::new(task_registry(&state, &search));
    TestApp {
        _state: state_dir,
        _dir: dir,
        media,
        state,
        registry,
        search,
        identity: Some(crate::testutil::member(true)),
    }
}

/// Sends `req` through the whole router, security layers included.
async fn call(app: &TestApp, mut req: Request<Body>) -> axum::response::Response {
    if let Some(identity) = &app.identity
        && req
            .extensions()
            .get::<vaultauth::AssumeIdentity>()
            .is_none()
    {
        req.extensions_mut()
            .insert(vaultauth::AssumeIdentity(identity.clone()));
    }
    router(
        app.state.clone(),
        Arc::clone(&app.registry),
        Arc::clone(&app.search),
    )
    .oneshot(req)
    .await
    .unwrap()
}

async fn get(app: &TestApp, uri: &str) -> (StatusCode, String, Option<String>) {
    let req = Request::get(uri)
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    let resp = call(app, req).await;
    let status = resp.status();
    let ctype = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|v| v.to_str().unwrap().to_owned());
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap(), ctype)
}

/// The `href`s of the cards in a page or fragment, in order.
fn cards(html: &str) -> Vec<String> {
    html.split(r#"<article class="card no-padding "#)
        .skip(1)
        .filter_map(|s| s.split_once(r#"<a href=""#)?.1.split('"').next())
        .map(str::to_owned)
        .collect()
}

/// The next-page link, unescaped.
fn next(html: &str) -> Option<String> {
    let start = html.find(r#"data-next href=""#)? + r#"data-next href=""#.len();
    let rest = &html[start..];
    Some(rest[..rest.find('"').unwrap()].replace("&amp;", "&"))
}

/// Follows `partial=1` pages from `first` (a query string) to the end.
async fn all_pages(app: &TestApp, path: &str, first: &str) -> (Vec<String>, usize) {
    let mut seen = Vec::new();
    let mut query = first.to_owned();
    let mut pages = 0;
    loop {
        let (status, body, _) = get(app, &format!("{path}{query}&partial=1")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let batch = cards(&body);
        assert!(batch.len() <= views::PAGE_SIZE);
        seen.extend(batch);
        pages += 1;
        match next(&body) {
            Some(q) => query = q,
            None => return (seen, pages),
        }
    }
}

fn view(rel: &str) -> String {
    views::url("/view", rel)
}

fn studio(n: usize) -> Vec<(String, usize)> {
    let mut files: Vec<_> = (1..=n)
        .map(|i| (format!("pro/S/clip {i}.mp4"), i))
        .collect();
    for d in ["b", "A", "c"] {
        files.push((format!("pro/S/{d}/inner.jpg"), 1000));
    }
    files
}

#[tokio::test]
async fn pages_cover_a_folder_once_in_natural_order() {
    let app = app(&studio(150));
    let (seen, pages) = all_pages(&app, "/pro/S", "?sort=name").await;
    assert_eq!(pages, 3);
    let mut expected: Vec<String> = ["A", "b", "c"]
        .iter()
        .map(|d| views::url("", &format!("pro/S/{d}")))
        .collect();
    expected.extend((1..=150).map(|i| view(&format!("pro/S/clip {i}.mp4"))));
    assert_eq!(seen, expected);
}

/// The links in the page's More like this column, in order.
fn related_links(html: &str) -> Vec<String> {
    let Some(start) = html.find("class=\"related\"") else {
        return Vec::new();
    };
    let list = &html[start..];
    let list = &list[..list.find("</aside>").unwrap()];
    list.match_indices("href=\"")
        .map(|(i, m)| {
            let rest = &list[i + m.len()..];
            rest[..rest.find('"').unwrap()].to_owned()
        })
        .collect()
}

#[tokio::test]
async fn more_like_this_replaces_in_this_folder() {
    // Different sizes, so no two files share a content ID (copies are never
    // recommended).
    let app = app(&[
        ("pro/S/b.mp4".to_owned(), 1),
        ("pro/S/a.mp4".to_owned(), 2),
        ("pro/S/c.mp4".to_owned(), 3),
        ("pro/S/Sub/nested.mp4".to_owned(), 4),
        ("pro/S/photo.jpg".to_owned(), 5),
        ("pro/T/d.mp4".to_owned(), 6),
        ("pro/T/e.mp4".to_owned(), 7),
        ("pro/U/alone.mp4".to_owned(), 8),
    ]);
    // The recommender follows the catalogue on its own thread.
    eventually("the recommender to see the library", || {
        app.state
            .recommend
            .more_like_this("pro/S/b.mp4", None)
            .len()
            == 3
    })
    .await;
    let (status, html, _) = get(&app, "/view/pro/S/b.mp4").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("More like this"));
    assert!(!html.contains("In this folder"));
    assert!(!html.contains(">Previous<") && !html.contains(">Next<"));
    // The studio links them, even across folders (the nested file also has
    // its sub-studio, so it is a little less alike). The photo in the same
    // folder is neither recommended nor used to top up: photos only go
    // with photos.
    assert_eq!(
        related_links(&html),
        [
            "/view/pro/S/a.mp4",
            "/view/pro/S/c.mp4",
            "/view/pro/S/Sub/nested.mp4"
        ]
    );
    let (_, html, _) = get(&app, "/view/pro/S/photo.jpg").await;
    assert!(related_links(&html).is_empty());
    // Nothing else in its studio, nothing else in its folder.
    let (_, html, _) = get(&app, "/view/pro/U/alone.mp4").await;
    assert!(related_links(&html).is_empty());
    assert!(!html.contains("More like this"));
}

#[tokio::test]
async fn more_like_this_tops_up_from_the_folder_after_the_file() {
    // Files straight in a section have no studio: nothing links them, so
    // the column is the folder, starting after the file and wrapping round.
    let app = app(&[
        ("pro/x1.mp4".to_owned(), 1),
        ("pro/x2.mp4".to_owned(), 1),
        ("pro/x3.mp4".to_owned(), 1),
        ("pro/zz.jpg".to_owned(), 1),
    ]);
    let (_, html, _) = get(&app, "/view/pro/x2.mp4").await;
    assert_eq!(
        related_links(&html),
        ["/view/pro/x3.mp4", "/view/pro/x1.mp4"]
    );
    let (_, html, _) = get(&app, "/view/pro/x3.mp4").await;
    assert_eq!(
        related_links(&html),
        ["/view/pro/x1.mp4", "/view/pro/x2.mp4"]
    );
}

#[tokio::test]
async fn sort_direction_and_folder_placement() {
    let app = app(&studio(5));
    let (seen, _) = all_pages(&app, "/pro/S", "?sort=size&dir=desc&folders=last").await;
    let mut expected: Vec<String> = (1..=5)
        .rev()
        .map(|i| view(&format!("pro/S/clip {i}.mp4")))
        .collect();
    expected.extend(
        ["A", "b", "c"]
            .iter()
            .map(|d| views::url("", &format!("pro/S/{d}"))),
    );
    // Equal folder sizes: descending reverses their name tiebreak too.
    expected[5..].reverse();
    assert_eq!(seen, expected);

    // Mixed: the 1000-byte folders sort among the files by size.
    let (seen, _) = all_pages(&app, "/pro/S", "?sort=size&dir=asc&folders=mixed").await;
    assert_eq!(seen.len(), 8);
    assert_eq!(seen[0], view("pro/S/clip 1.mp4"));
    assert_eq!(seen[5], views::url("", "pro/S/A"));

    // The kind filter applies to files; folders stay.
    let (seen, _) = all_pages(&app, "/pro/S", "?kind=photo&sort=name").await;
    assert_eq!(seen.len(), 3);
}

#[tokio::test]
async fn paging_survives_files_added_between_pages() {
    let app = app(&studio(100));
    let (_, body, _) = get(&app, "/pro/S?sort=name&partial=1").await;
    let mut seen = cards(&body);
    let mut query = next(&body).unwrap();

    // Files land before and after the cursor while the client is scrolling.
    write(&app.media, "pro/S/clip 0.mp4", 1);
    write(&app.media, "pro/S/clip 1000.mp4", 1);
    app.state.lib.tasks().rescan.trigger().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.state.lib.stats("pro").items < 105 {
        assert!(Instant::now() < deadline, "index never saw the new files");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    loop {
        let (_, body, _) = get(&app, &format!("/pro/S{query}&partial=1")).await;
        seen.extend(cards(&body));
        match next(&body) {
            Some(q) => query = q,
            None => break,
        }
    }
    let unique: HashSet<_> = seen.iter().collect();
    assert_eq!(unique.len(), seen.len(), "a card was repeated");
    for i in 1..=100 {
        assert!(
            seen.contains(&view(&format!("pro/S/clip {i}.mp4"))),
            "clip {i} skipped"
        );
    }
    assert!(
        !seen.contains(&view("pro/S/clip 0.mp4")),
        "inserted behind the cursor"
    );
    assert!(seen.contains(&view("pro/S/clip 1000.mp4")));
}

#[tokio::test]
async fn full_page_has_controls_and_a_no_js_next_link() {
    let app = app(&studio(70));
    let (status, body, ctype) = get(&app, "/pro/S?sort=added&kind=video").await;
    assert_eq!(status, StatusCode::OK);
    assert!(ctype.unwrap().starts_with("text/html"));
    assert!(body.contains("<form class=\"row browsebar\" method=\"get\" data-browse"));
    assert!(body.contains(r#"<option value="added" selected>"#));
    assert!(body.contains(r#"<option value="desc" selected>"#));
    assert!(body.contains(r#"<input type="hidden" name="kind" value="video">"#));
    assert!(body.contains(r#"id="items""#));
    assert!(body.contains(r#"src="/static/browse.js""#));
    // Chips keep the order and swap the kind.
    assert!(body.contains(
        r#"data-kind="photo" href="?kind=photo&amp;sort=added&amp;dir=desc&amp;folders=first""#
    ));
    assert_eq!(cards(&body).len(), views::PAGE_SIZE);
    // The next link works as a plain full page too.
    let (status, rest, _) = get(&app, &format!("/pro/S{}", next(&body).unwrap())).await;
    assert_eq!(status, StatusCode::OK);
    assert!(rest.contains("<!DOCTYPE html>"));
    assert_eq!(cards(&rest).len(), 70 + 3 - views::PAGE_SIZE);
    assert!(next(&rest).is_none());
}

#[tokio::test]
async fn bad_cursors_are_rejected_and_bad_settings_ignored() {
    let app = app(&studio(70));
    let (_, body, _) = get(&app, "/pro/S?sort=name&partial=1").await;
    let cursor = next(&body).unwrap();
    let after = cursor.rsplit_once("after=").unwrap().1;

    let (status, _, _) = get(&app, "/pro/S?after=not*base64").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // A cursor only fits the order it was made for.
    let (status, _, _) = get(&app, &format!("/pro/S?sort=size&after={after}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let long = "A".repeat(5000);
    let (status, _, _) = get(&app, &format!("/pro/S?after={long}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body, _) = get(
        &app,
        "/pro/S?sort=bogus&dir=sideways&folders=%3Cx%3E&kind=x&partial=1",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cards(&body).len(), views::PAGE_SIZE);
    let (status, _, _) = get(&app, "/pro/missing?sort=name").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = get(&app, "/pro/..%2F..%2Fetc").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn empty_folder_and_scripts() {
    let app = app(&[]);
    let (status, body, _) = get(&app, "/amateur").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Nothing here yet"));
    assert!(!body.contains("data-browse"));
    let (status, body, _) = get(&app, "/amateur?partial=1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    for js in [
        "/static/browse.js",
        "/static/scroll.js",
        "/static/preview.js",
    ] {
        let (status, _, ctype) = get(&app, js).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ctype.as_deref(), Some("text/javascript; charset=utf-8"));
    }
}

/// Waits up to ten seconds for `done`.
async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn library_changes_reach_the_metadata_store() {
    let app = app(&[("pro/S/a.mp4".to_owned(), 10)]);
    let cache = Arc::clone(app.state.meta.cache());
    // The worker's startup scan records the existing file (as unreadable:
    // it is a placeholder, not a real video).
    eventually("startup scan", || cache.get("pro/S/a.mp4").is_some()).await;

    write(&app.media, "pro/S/b.mp4", 5);
    app.state.lib.tasks().rescan.trigger().unwrap();
    eventually("new file to be read", || cache.get("pro/S/b.mp4").is_some()).await;

    std::fs::remove_file(app.media.join("pro/S/a.mp4")).unwrap();
    app.state.lib.tasks().rescan.trigger().unwrap();
    eventually("removed file to be dropped", || {
        cache.get("pro/S/a.mp4").is_none()
    })
    .await;
    assert!(cache.get("pro/S/b.mp4").is_some());
}

/// Search results for `q`, by card link, once the search index has caught up.
async fn search_for(app: &TestApp, q: &str) -> Vec<String> {
    let (status, body, _) = get(app, &format!("/search?q={q}&sort=name")).await;
    assert_eq!(status, StatusCode::OK);
    cards(&body)
}

#[tokio::test]
async fn search_follows_the_catalogue() {
    let app = app(&[("pro/S/apple pie.mp4".to_owned(), 10)]);
    let mut found = Vec::new();
    for _ in 0..500 {
        found = search_for(&app, "apple").await;
        if !found.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(found, [view("pro/S/apple pie.mp4")]);

    // New and removed files.
    write(&app.media, "pro/S/apple tart.mp4", 5);
    std::fs::remove_file(app.media.join("pro/S/apple pie.mp4")).unwrap();
    app.state.lib.tasks().rescan.trigger().unwrap();
    let mut found = Vec::new();
    for _ in 0..500 {
        found = search_for(&app, "apple").await;
        if found == [view("pro/S/apple tart.mp4")] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(found, [view("pro/S/apple tart.mp4")]);

    // Metadata stored for a file reaches search through the catalogue.
    let cache = Arc::clone(app.state.meta.cache());
    eventually("the new file in the store", || {
        cache.get("pro/S/apple tart.mp4").is_some()
    })
    .await;
    let worker = Arc::clone(&app.state.metadata);
    tokio::task::spawn_blocking(move || worker.wait_idle())
        .await
        .unwrap();
    let stamp =
        cache
            .get("pro/S/apple tart.mp4")
            .unwrap()
            .stamp
            .unwrap_or(crate::meta::model::Stamp {
                mtime_ns: 0,
                size: 5,
            });
    let mut snapshot = crate::meta::model::Snapshot::default();
    snapshot.metadata.title = Some("Quince Dessert".to_owned());
    cache.put("pro/S/apple tart.mp4", stamp, Arc::new(snapshot));
    let mut found = Vec::new();
    for _ in 0..500 {
        found = search_for(&app, "quince").await;
        if !found.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(found, [view("pro/S/apple tart.mp4")]);
}

#[tokio::test]
async fn stored_metadata_drives_release_and_added_sorting() {
    use crate::meta::{cache::from_ns, model::Snapshot};

    let files: Vec<_> = ["x", "y", "z"]
        .iter()
        .map(|n| (format!("pro/S/{n}.mp4"), 1))
        .collect();
    let app = app(&files);
    let cache = Arc::clone(app.state.meta.cache());
    eventually("startup scan", || cache.len() == 3).await;
    // Let the pass finish reading the placeholders, so its results can't
    // land on top of the records written below.
    let worker = Arc::clone(&app.state.metadata);
    tokio::task::spawn_blocking(move || worker.wait_idle())
        .await
        .unwrap();

    let record = |rel: &str| {
        let index = app.state.lib.index();
        index.with_files(|t| t.get(t.id_of(rel).unwrap()).unwrap().clone())
    };

    // Release dates arrive from the pass (or the editor) after startup.
    for (name, date) in [("x", "2001"), ("y", "2003")] {
        let rel = format!("pro/S/{name}.mp4");
        let stamp = cache
            .get(&rel)
            .unwrap()
            .stamp
            .unwrap_or(crate::meta::model::Stamp {
                mtime_ns: 0,
                size: 1,
            });
        let mut snapshot = Snapshot::default();
        snapshot.metadata.date = Some(date.to_owned());
        cache.put(&rel, stamp, Arc::new(snapshot));
    }
    eventually("release dates in the catalogue", || {
        record("pro/S/y.mp4").released() == Some("2003")
    })
    .await;
    // Dated first, newest first; undated last.
    let (seen, _) = all_pages(&app, "/pro/S", "?sort=released&dir=desc").await;
    assert_eq!(
        seen,
        [
            view("pro/S/y.mp4"),
            view("pro/S/x.mp4"),
            view("pro/S/z.mp4")
        ]
    );

    // A remembered date added replaces the file's own times.
    let old = cache.get("pro/S/z.mp4").unwrap();
    cache.update("pro/S/z.mp4", |_| crate::meta::cache::Record {
        added: from_ns(1),
        ..old.clone()
    });
    eventually("date added in the catalogue", || {
        record("pro/S/z.mp4").added == 1
    })
    .await;
    let (seen, _) = all_pages(&app, "/pro/S", "?sort=added&dir=asc").await;
    assert_eq!(seen[0], view("pro/S/z.mp4"));
}

#[test]
fn the_initial_scan_uses_remembered_dates_added() {
    use crate::meta::cache::{MetaCache, MetaState, Record, from_ns, to_ns};

    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("media");
    write(&media, "pro/old.mp4", 1);
    write(&media, "pro/new.mp4", 1);
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let cache =
        Arc::new(MetaCache::open(dir.path().join("meta.json"), Arc::clone(&clock)).unwrap());
    cache.update("pro/old.mp4", |_| Record {
        stamp: None,
        added: from_ns(42),
        state: MetaState::Pending,
    });
    let lib =
        Library::with_metadata(media, &clock, &cache, crate::index::ScanRules::default()).unwrap();
    let added = |rel: &str| {
        lib.index()
            .with_files(|t| t.get(t.id_of(rel).unwrap()).unwrap().added)
    };
    assert_eq!(added("pro/old.mp4"), 42);
    assert!(added("pro/new.mp4") > to_ns(SystemTime::UNIX_EPOCH));
}

/// Sends a mutating API request as the editor does.
async fn send(
    app: &TestApp,
    method: &str,
    uri: &str,
    json: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header("X-PornVault-Request", "1")
        .header(header::CONTENT_TYPE, "application/json")
        .body(json.map_or_else(Body::empty, |j| Body::from(j.to_string())))
        .unwrap();
    let resp = call(app, req).await;
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

/// A library with a photo and a 3 s video, `pro/S/a.mkv`, whose metadata has
/// been read. Editing is off.
async fn app_with_video() -> (TestApp, PathBuf) {
    let app = app(&[("amateur/x/photo.jpg".to_owned(), 10)]);
    let video = app.media.join("pro/S/a.mkv");
    std::fs::create_dir_all(video.parent().unwrap()).unwrap();
    let made = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=320x240:rate=12:duration=3")
        .args(["-pix_fmt", "yuv420p"])
        .arg(&video)
        .status()
        .unwrap();
    assert!(made.success());
    app.state.lib.tasks().rescan.trigger().unwrap();
    let cache = Arc::clone(app.state.meta.cache());
    eventually("the video to be read", || {
        cache
            .get("pro/S/a.mkv")
            .is_some_and(|r| matches!(&r.state, crate::meta::cache::MetaState::Ready(_)))
    })
    .await;
    (app, video)
}

/// Sends a GET and returns the raw response.
async fn get_bytes(app: &TestApp, uri: &str) -> (StatusCode, header::HeaderMap, Vec<u8>) {
    get_if(app, uri, None).await
}

/// [`get_bytes`], revalidating a cached copy tagged `etag` if given.
async fn get_if(
    app: &TestApp,
    uri: &str,
    etag: Option<&header::HeaderValue>,
) -> (StatusCode, header::HeaderMap, Vec<u8>) {
    let mut req = Request::get(uri).header(header::HOST, "localhost");
    if let Some(etag) = etag {
        req = req.header(header::IF_NONE_MATCH, etag);
    }
    let req = req.body(Body::empty()).unwrap();
    let resp = call(app, req).await;
    let (parts, body) = resp.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (parts.status, parts.headers, body.to_vec())
}

/// Saves `metadata` (and `action`, an editor cover action, for `slot`:
/// `cover` for the still, `preview` for the animated one) for `pro/S/a.mkv`.
async fn save_video(
    app: &TestApp,
    edit: impl FnOnce(&mut serde_json::Value),
    slot: &str,
    action: serde_json::Value,
) -> serde_json::Value {
    let (status, current) = send(app, "GET", "/api/meta/pro/S/a.mkv", None).await;
    assert_eq!(status, StatusCode::OK);
    let mut metadata = current["snapshot"]["metadata"].clone();
    edit(&mut metadata);
    let (status, saved) = send(
        app,
        "PUT",
        "/api/meta/pro/S/a.mkv",
        Some(serde_json::json!({
            "expected_etag": current["etag"],
            "metadata": metadata,
            slot: action,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    saved
}

#[tokio::test]
async fn generated_thumbnails_are_embedded_as_webp_covers() {
    if !have_ffmpeg() {
        return;
    }
    let (mut app, _) = app_with_video().await;

    let generate = "/api/cover-generate/animated/pro/S/a.mkv";
    let (status, _) = send(&app, "POST", generate, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "editing is off");
    app.state.policy = Policy { editing: true };
    let (status, _) = send(
        &app,
        "POST",
        "/api/cover-generate/still/amateur/x/photo.jpg",
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "photos have none"
    );
    let (status, _) = send(&app, "POST", "/api/cover-generate/other/pro/S/a.mkv", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    for (variant, animated, slot) in [("still", false, "cover"), ("animated", true, "preview")] {
        let (status, staged) = send(
            &app,
            "POST",
            &format!("/api/cover-generate/{variant}/pro/S/a.mkv"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{variant}: {staged}");
        assert_eq!(staged["cover"]["mime"], "image/webp");
        assert_eq!(staged["cover"]["animated"], animated);

        let cover = serde_json::json!({ "action": "set", "token": staged["token"] });
        let saved = save_video(&app, |_| {}, slot, cover).await;
        assert_eq!(saved["snapshot"][slot], staged["cover"], "{variant}");
    }
}

#[tokio::test]
async fn embedded_previews_are_served_as_they_are_and_survive_edits() {
    if !have_ffmpeg() {
        return;
    }
    let (mut app, _) = app_with_video().await;
    app.state.policy = Policy { editing: true };
    let preview = "/preview/pro/S/a.mkv";

    // A preview made from the video itself, then cached by a grid visit. The
    // browser keeps it but asks each time, and is told it still holds it.
    let (status, headers, made) = get_bytes(&app, preview).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "private, max-age=0, stale-while-revalidate=604800"
    );
    let etag = headers[header::ETAG].clone();
    let (status, headers, body) = get_if(&app, preview, Some(&etag)).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "private, max-age=0, stale-while-revalidate=604800"
    );
    assert!(body.is_empty());

    // Embedding a preview: the grid serves those very bytes.
    let (_, staged) = send(
        &app,
        "POST",
        "/api/cover-generate/animated/pro/S/a.mkv",
        None,
    )
    .await;
    let (status, _, embedded) = get_bytes(&app, staged["preview_url"].as_str().unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let cover = serde_json::json!({ "action": "set", "token": staged["token"] });
    save_video(&app, |_| {}, "preview", cover).await;
    // Until it is copied out, the one made before stands in for it.
    let (status, headers, body) = get_bytes(&app, preview).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(body, made);
    let mut body = Vec::new();
    let mut new_etag = None;
    for _ in 0..100 {
        // A browser holding the old preview keeps it while it stands in
        // (it is the same file), then gets the new one.
        let (status, headers, b) = get_if(&app, preview, Some(&etag)).await;
        if status == StatusCode::OK && headers[header::CACHE_CONTROL] != "no-store" {
            body = b;
            new_etag = Some(headers[header::ETAG].clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(body, embedded, "extracted, not made again");

    // A metadata edit keeps the cover and the pictures: the preview is
    // carried over to the new stamp, not stale while a new one is made.
    save_video(
        &app,
        |m| m["title"] = serde_json::json!("Renamed"),
        "cover",
        serde_json::json!({ "action": "keep" }),
    )
    .await;
    let (status, headers, body) = get_bytes(&app, preview).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "private, max-age=0, stale-while-revalidate=604800"
    );
    assert_eq!(body, embedded);
    // Carried over, it is the same file: a browser holding it keeps it.
    let new_etag = new_etag.expect("the extracted preview was served");
    assert_ne!(new_etag, etag);
    let (status, _, _) = get_if(&app, preview, Some(&new_etag)).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    let (status, headers, _) = get_bytes(&app, "/thumb/pro/S/a.mkv").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "private, max-age=0, stale-while-revalidate=604800"
    );
}

#[tokio::test]
async fn cards_and_item_pages_show_titles_over_file_names() {
    use crate::meta::model::{Snapshot, Stamp};

    let files: Vec<_> = ["a", "b", "c"]
        .iter()
        .map(|n| (format!("pro/S/{n}.mp4"), 1))
        .collect();
    let app = app(&files);
    let cache = Arc::clone(app.state.meta.cache());
    eventually("startup scan", || cache.len() == 3).await;
    let worker = Arc::clone(&app.state.metadata);
    tokio::task::spawn_blocking(move || worker.wait_idle())
        .await
        .unwrap();

    // a: a real title; b: only whitespace; c: no title at all.
    for (name, title) in [("a", Some("  Zebra ")), ("b", Some(" \t "))] {
        let rel = format!("pro/S/{name}.mp4");
        let stamp = cache.get(&rel).unwrap().stamp.unwrap_or(Stamp {
            mtime_ns: 0,
            size: 1,
        });
        let mut snapshot = Snapshot::default();
        snapshot.metadata.title = title.map(str::to_owned);
        cache.put(&rel, stamp, Arc::new(snapshot));
    }
    let index = app.state.lib.index();
    eventually("titles in the catalogue", || {
        index.with_files(|t| {
            let id = t.id_of("pro/S/a.mp4").unwrap();
            t.get(id).unwrap().meta.snapshot().is_some()
        })
    })
    .await;

    let (_, body, _) = get(&app, "/pro/S").await;
    assert!(body.contains(r#"title="Zebra">Zebra</div>"#), "{body}");
    assert!(body.contains(r#"title="b.mp4">b.mp4</div>"#), "{body}");
    assert!(body.contains(r#"title="c.mp4">c.mp4</div>"#), "{body}");

    let (_, body, _) = get(&app, &view("pro/S/a.mp4")).await;
    assert!(body.contains("<title>Zebra · PornVault</title>"), "{body}");
    assert!(
        body.contains(r#"<span class="here">Zebra</span>"#),
        "{body}"
    );
    assert!(body.contains("a.mp4"), "the file line keeps the file name");
    // More like this cards show titles too, with the studio below.
    let (_, body, _) = get(&app, &view("pro/S/b.mp4")).await;
    assert!(
        body.contains(r#"title="Zebra">Zebra</div><div class="sub">S</div>"#),
        "{body}"
    );
    assert!(body.contains("<title>b.mp4 · PornVault</title>"), "{body}");

    // Name sorts by title, else file name; Filename by file name only.
    let (seen, _) = all_pages(&app, "/pro/S", "?sort=name").await;
    let in_order = |names: [&str; 3]| names.map(|n| view(&format!("pro/S/{n}.mp4")));
    assert_eq!(seen, in_order(["b", "c", "a"]));
    let (seen, _) = all_pages(&app, "/pro/S", "?sort=name&dir=desc").await;
    assert_eq!(seen, in_order(["a", "c", "b"]));
    let (seen, _) = all_pages(&app, "/pro/S", "?sort=filename").await;
    assert_eq!(seen, in_order(["a", "b", "c"]));
    let (_, body, _) = get(&app, "/pro/S").await;
    assert!(
        body.contains(r#"value="filename""#),
        "the sort menu offers it"
    );

    // Search offers both too (it follows the catalogue on its own thread).
    let mut found = Vec::new();
    for _ in 0..500 {
        let (_, body, _) = get(&app, "/search?q=mp4&sort=name").await;
        found = cards(&body);
        if found == in_order(["b", "c", "a"]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(found, in_order(["b", "c", "a"]));
    let (_, body, _) = get(&app, "/search?q=mp4&sort=filename").await;
    assert_eq!(cards(&body), in_order(["a", "b", "c"]), "{body}");
}

#[tokio::test]
async fn the_status_panel_generates_every_thumbnail_up_front() {
    if !have_ffmpeg() {
        return;
    }
    let (mut app, _) = app_with_video().await;
    app.state.policy = Policy { editing: true };
    let run = "/api/tasks/thumbnail-backfill/run";
    let task = |snapshot: &serde_json::Value| {
        snapshot["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == "thumbnail-backfill")
            .cloned()
            .unwrap()
    };
    let backfill = Arc::clone(&app.state.backfill);
    let finished = || {
        matches!(
            crate::tasks::BackgroundTask::status(&*backfill),
            crate::tasks::TaskStatus::Finished { .. }
        )
    };

    let (status, snapshot) = send(&app, "POST", run, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{snapshot}");
    assert_eq!(task(&snapshot)["triggerable"], true);
    eventually("the backfill", finished).await;
    // The video's still and preview; the placeholder photo can't be decoded.
    let (_, snapshot) = send(&app, "GET", "/api/status", None).await;
    let t = task(&snapshot);
    assert_eq!(t["detail"], "2 made, 0 already there, 1 failed", "{t}");
    assert_eq!(t["error"], "1 thumbnail could not be made", "{t}");
    for route in ["/thumb", "/preview"] {
        let lookup = app.state.thumbs.lookup(
            &app.media.join("pro/S/a.mkv"),
            app.state.lib.media_entry("pro/S/a.mkv").unwrap().2,
            crate::library::Kind::Video,
            if route == "/thumb" {
                crate::thumbs::Variant::Still
            } else {
                crate::thumbs::Variant::Animated
            },
            false,
        );
        assert!(
            matches!(lookup, crate::thumbs::Lookup::Hit(_)),
            "{route}: {lookup:?}"
        );
    }

    // A second run finds them made, and doesn't retry the photo yet.
    let (status, _) = send(&app, "POST", run, None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    eventually("the second backfill", || {
        finished()
            && crate::tasks::BackgroundTask::detail(&*backfill).as_deref()
                == Some("0 made, 2 already there, 1 failed")
    })
    .await;
}

#[tokio::test]
async fn media_files_may_not_be_stored_by_shared_caches() {
    let app = app(&[("pro/S/a.mp4".to_owned(), 16)]);
    for uri in ["/file/pro/S/a.mp4", "/download/pro/S/a.mp4"] {
        let (status, headers, body) = get_bytes(&app, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(headers[header::CACHE_CONTROL], "private", "{uri}");
        assert_eq!(body.len(), 16, "{uri}");
    }
}
