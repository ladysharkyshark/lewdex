//! HTTP-level tests: the real router, driven with `oneshot` against a
//! temporary library of placeholder files.
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use tower::ServiceExt;

use super::{AppState, Library, MetaStore, Policy, Thumbs, router, task_registry, views};
use crate::{
    clock::{Clock, SystemClock},
    meta::worker::{FileList, FsReader, MetadataWorker},
    search::live::SearchService,
    tasks::{TaskRegistry, Triggerable},
};

struct TestApp {
    _dir: tempfile::TempDir,
    media: PathBuf,
    state: AppState,
    registry: Arc<TaskRegistry>,
    search: Arc<SearchService>,
}

fn write(root: &Path, rel: &str, len: usize) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, vec![0; len]).unwrap();
}

fn app(files: &[(String, usize)]) -> TestApp {
    let dir = tempfile::tempdir().unwrap();
    let media = dir.path().join("media");
    let cache = dir.path().join("cache");
    for (rel, len) in files {
        write(&media, rel, *len);
    }
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let meta = Arc::new(MetaStore::new(&cache, Arc::clone(&clock)).unwrap());
    let lib = Arc::new(Library::new(media.clone(), &clock).unwrap());
    let listing = Arc::clone(&lib);
    let files: FileList = Arc::new(move || {
        listing
            .files()
            .into_iter()
            .map(|(path, f)| (f.rel, path))
            .collect()
    });
    let metadata = Arc::new(
        MetadataWorker::start(Arc::clone(meta.cache()), Arc::new(FsReader), files).unwrap(),
    );
    let state = AppState {
        lib,
        thumbs: Arc::new(Thumbs::new(cache.join("thumbs"), false).unwrap()),
        meta,
        metadata,
        policy: Policy { editing: false },
    };
    let search = Arc::new(SearchService::new(clock));
    let registry = Arc::new(task_registry(&state, &search));
    TestApp {
        _dir: dir,
        media,
        state,
        registry,
        search,
    }
}

async fn get(app: &TestApp, uri: &str) -> (StatusCode, String, Option<String>) {
    let req = Request::get(uri)
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    let resp = router(
        app.state.clone(),
        Arc::clone(&app.registry),
        Arc::clone(&app.search),
    )
    .oneshot(req)
    .await
    .unwrap();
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
    html.split(r#"<a class="card" href=""#)
        .skip(1)
        .map(|s| s[..s.find('"').unwrap()].to_owned())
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
    assert!(body.contains("<form class=\"browsebar\" method=\"get\" data-browse"));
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
