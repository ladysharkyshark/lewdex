//! HTTP-level tests: the real router, driven with `vaulttest::Req` against a
//! temporary library of placeholder files.
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use axum::http::{Method, StatusCode, header};
use vaultauth::{AssumeIdentity, Identity};
use vaulttest::{Req, Resp};

use crate::testutil::{cards, have_ffmpeg, next_page};

use super::{App, AppState, Library, Policy, router, views};
use crate::{
    security::AllowedHosts,
    settings::{Settings, Vars},
};

mod access;
mod api;
mod files;
mod for_you;
mod guards;
mod history;
mod limits;
mod media;
mod media_ids;
mod recommend;
mod sidecars;
mod user_data;
use crate::{
    clock::{Clock, SystemClock},
    search::live::SearchService,
    tasks::{BackgroundTask, TaskRegistry},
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
    let dir = crate::testutil::scratch();
    let media = dir.path().join("media");
    for (section, kind, icon) in [
        (crate::library::PRO, "pro", "movie"),
        (crate::library::AMATEUR, "amateur", "photo_camera"),
    ] {
        std::fs::create_dir_all(media.join(section)).unwrap();
        std::fs::write(
            media.join(section).join(crate::sections::defs::FILE),
            format!("type = \"{kind}\"\nname = \"{section}\"\nicon = \"{icon}\"\n"),
        )
        .unwrap();
    }
    for (rel, len) in files {
        write(&media, rel, *len);
    }
    let mut settings = Settings::from_vars(&Vars::from_pairs(&[])).unwrap();
    settings.media_root = media.clone();
    settings.cache_dir = dir.path().join("cache");
    settings.state_dir = dir.path().join("state");
    settings.embedded_thumbs = false;
    settings.editing = false;
    settings.rating_min_votes = 2;
    settings.allowed_hosts = AllowedHosts::parse("vault.example");
    settings.recommend = rec_config;
    let App {
        state,
        registry,
        search,
        _state_dir,
    } = App::open(&settings).unwrap();
    TestApp {
        _state: _state_dir,
        _dir: dir,
        media,
        state,
        registry,
        search,
        identity: Some(vaultauth::fixtures::admin()),
    }
}

impl TestApp {
    /// A request through the whole router, security layers included, from
    /// [`TestApp::identity`] unless [`As::as_`] says otherwise.
    fn req(&self, method: Method, uri: &str) -> Req {
        let router = router(
            self.state.clone(),
            Arc::clone(&self.registry),
            Arc::clone(&self.search),
        );
        let req = Req::new(router, method, uri);
        match &self.identity {
            Some(who) => req.extension(AssumeIdentity(who.clone())),
            None => req,
        }
    }

    fn get(&self, uri: &str) -> Req {
        self.req(Method::GET, uri)
    }
}

/// Sends a request as someone else.
trait As {
    fn as_(self, who: &Identity) -> Self;
}

impl As for Req {
    fn as_(self, who: &Identity) -> Req {
        self.extension(AssumeIdentity(who.clone()))
    }
}

/// Votes on `path` as `who`, as the player's buttons do.
async fn rate(
    app: &TestApp,
    who: &Identity,
    path: &str,
    vote: &str,
) -> (StatusCode, serde_json::Value) {
    let r = app
        .req(Method::POST, "/api/rating")
        .as_(who)
        .json(&serde_json::json!({ "path": path, "vote": vote }))
        .send()
        .await;
    (r.status, r.json)
}

/// Follows `partial=1` pages from `first` (a query string) to the end.
async fn all_pages(app: &TestApp, path: &str, first: &str) -> (Vec<String>, usize) {
    let mut seen = Vec::new();
    let mut query = first.to_owned();
    let mut pages = 0;
    loop {
        let Resp { status, body, .. } = app.get(&format!("{path}{query}&partial=1")).send().await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let batch = cards(&body);
        assert!(batch.len() <= views::PAGE_SIZE);
        seen.extend(batch);
        pages += 1;
        match next_page(&body) {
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
    let Resp {
        status, body: html, ..
    } = app.get("/view/pro/S/b.mp4").send().await;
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
    let Resp { body: html, .. } = app.get("/view/pro/S/photo.jpg").send().await;
    assert!(related_links(&html).is_empty());
    // Nothing else in its studio, nothing else in its folder.
    let Resp { body: html, .. } = app.get("/view/pro/U/alone.mp4").send().await;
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
    let Resp { body: html, .. } = app.get("/view/pro/x2.mp4").send().await;
    assert_eq!(
        related_links(&html),
        ["/view/pro/x3.mp4", "/view/pro/x1.mp4"]
    );
    let Resp { body: html, .. } = app.get("/view/pro/x3.mp4").send().await;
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
    let Resp { body, .. } = app.get("/pro/S?sort=name&partial=1").send().await;
    let mut seen = cards(&body);
    let mut query = next_page(&body).unwrap();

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
        let Resp { body, .. } = app.get(&format!("/pro/S{query}&partial=1")).send().await;
        seen.extend(cards(&body));
        match next_page(&body) {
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
    let Resp {
        status,
        body,
        content_type: ctype,
        ..
    } = app.get("/pro/S?sort=added&kind=video").send().await;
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
    let Resp {
        status, body: rest, ..
    } = app
        .get(&format!("/pro/S{}", next_page(&body).unwrap()))
        .send()
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(rest.contains("<!DOCTYPE html>"));
    assert_eq!(cards(&rest).len(), 70 + 3 - views::PAGE_SIZE);
    assert!(next_page(&rest).is_none());
}

#[tokio::test]
async fn bad_cursors_are_rejected_and_bad_settings_ignored() {
    let app = app(&studio(70));
    let Resp { body, .. } = app.get("/pro/S?sort=name&partial=1").send().await;
    let cursor = next_page(&body).unwrap();
    let after = cursor.rsplit_once("after=").unwrap().1;

    let Resp { status, .. } = app.get("/pro/S?after=not*base64").send().await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // A cursor only fits the order it was made for.
    let Resp { status, .. } = app
        .get(&format!("/pro/S?sort=size&after={after}"))
        .send()
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let long = "A".repeat(5000);
    let Resp { status, .. } = app.get(&format!("/pro/S?after={long}")).send().await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let Resp { status, body, .. } = app
        .get("/pro/S?sort=bogus&dir=sideways&folders=%3Cx%3E&kind=x&partial=1")
        .send()
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cards(&body).len(), views::PAGE_SIZE);
    let Resp { status, .. } = app.get("/pro/missing?sort=name").send().await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let Resp { status, .. } = app.get("/pro/..%2F..%2Fetc").send().await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn layout_switch_keeps_the_choice_in_a_cookie() {
    let app = app(&studio(2));
    let Resp { body, .. } = app.get("/pro/S").send().await;
    assert!(body.contains(r#"<body>"#), "grid by default");
    assert!(body.contains(r#"action="/layout""#));
    assert!(!body.contains("masonry.js"));

    let Resp {
        status,
        headers,
        location,
        ..
    } = app
        .req(Method::POST, "/layout")
        .form("layout=masonry&back=%2Fpro%2FS%3Fsort%3Dsize")
        .send()
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/pro/S?sort=size"));
    let cookie = headers[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie.starts_with("layout=masonry;"), "{cookie}");

    let Resp { body, .. } = app.get("/pro/S").cookie("a=1; layout=masonry").send().await;
    assert!(body.contains(r#"<body class="masonry">"#));
    assert!(body.contains("/static/masonry.js"));

    // Back to the grid forgets it; a foreign `back` goes home.
    let Resp {
        headers, location, ..
    } = app
        .req(Method::POST, "/layout")
        .form("layout=grid&back=%2F%2Fevil.example")
        .send()
        .await;
    assert_eq!(location.as_deref(), Some("/"));
    let cookie = headers[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie.contains("Max-Age=0"), "{cookie}");
}

#[tokio::test]
async fn empty_folder_and_scripts() {
    let app = app(&[]);
    let Resp { status, body, .. } = app.get("/amateur").send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Nothing here yet"));
    assert!(!body.contains("data-browse"));
    let Resp { status, body, .. } = app.get("/amateur?partial=1").send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    for js in [
        "/static/browse.js",
        "/static/scroll.js",
        "/static/preview.js",
        "/static/masonry.js",
    ] {
        let Resp {
            status,
            content_type: ctype,
            ..
        } = app.get(js).send().await;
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
    let Resp { status, body, .. } = app.get(&format!("/search?q={q}&sort=name")).send().await;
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
    use crate::{clock::from_unix_ns, meta::model::Snapshot};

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
    cache.update("pro/S/z.mp4", |_| crate::meta::records::Record {
        added: from_unix_ns(1),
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
    use crate::{
        clock::{from_unix_ns, unix_ns},
        meta::records::{MetaCache, MetaState, Record},
    };

    let dir = crate::testutil::scratch();
    let media = dir.path().join("media");
    write(&media, "pro/old.mp4", 1);
    write(&media, "pro/new.mp4", 1);
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let cache = Arc::new(
        MetaCache::open(
            dir.path().join(crate::meta::records::FILE_NAME),
            Arc::clone(&clock),
        )
        .unwrap(),
    );
    cache.update("pro/old.mp4", |_| Record {
        stamp: None,
        added: from_unix_ns(42),
        state: MetaState::Pending,
    });
    let lib =
        Library::with_metadata(media, &clock, &cache, crate::index::ScanRules::default()).unwrap();
    let added = |rel: &str| {
        lib.index()
            .with_files(|t| t.get(t.id_of(rel).unwrap()).unwrap().added)
    };
    assert_eq!(added("pro/old.mp4"), 42);
    assert!(added("pro/new.mp4") > unix_ns(SystemTime::UNIX_EPOCH));
}

/// A library with a photo and a 3 s video, `pro/S/a.mkv`, whose metadata has
/// been read. Editing is off.
async fn app_with_video() -> (TestApp, PathBuf) {
    let app = app(&[("amateur/x/photo.jpg".to_owned(), 10)]);
    let video = app.media.join("pro/S/a.mkv");
    std::fs::create_dir_all(video.parent().unwrap()).unwrap();
    crate::testutil::ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x240:rate=12:duration=3",
        "-pix_fmt",
        "yuv420p",
        video.to_str().unwrap(),
    ]);
    app.state.lib.tasks().rescan.trigger().unwrap();
    let cache = Arc::clone(app.state.meta.cache());
    eventually("the video to be read", || {
        cache
            .get("pro/S/a.mkv")
            .is_some_and(|r| matches!(&r.state, crate::meta::records::MetaState::Ready(_)))
    })
    .await;
    (app, video)
}

/// Saves `metadata` (and `action`, an editor cover action, for `slot`:
/// `cover` for the still, `preview` for the animated one) for `pro/S/a.mkv`.
async fn save_video(
    app: &TestApp,
    edit: impl FnOnce(&mut serde_json::Value),
    slot: &str,
    action: serde_json::Value,
) -> serde_json::Value {
    let Resp {
        status,
        json: current,
        ..
    } = app.req(Method::GET, "/api/meta/pro/S/a.mkv").send().await;
    assert_eq!(status, StatusCode::OK);
    let mut metadata = current["snapshot"]["metadata"].clone();
    edit(&mut metadata);
    let Resp {
        status,
        json: saved,
        ..
    } = app
        .req(Method::PUT, "/api/meta/pro/S/a.mkv")
        .json(&serde_json::json!({
            "expected_etag": current["etag"],
            "metadata": metadata,
            slot: action,
        }))
        .send()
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
    let Resp { status, .. } = app.req(Method::POST, generate).send().await;
    assert_eq!(status, StatusCode::FORBIDDEN, "editing is off");
    app.state.policy = Policy { editing: true };
    let Resp { status, .. } = app
        .req(
            Method::POST,
            "/api/cover-generate/still/amateur/x/photo.jpg",
        )
        .send()
        .await;
    assert_eq!(
        status,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "photos have none"
    );
    let Resp { status, .. } = app
        .req(Method::POST, "/api/cover-generate/other/pro/S/a.mkv")
        .send()
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    for (variant, animated, slot) in [("still", false, "cover"), ("animated", true, "preview")] {
        let Resp {
            status,
            json: staged,
            ..
        } = app
            .req(
                Method::POST,
                &format!("/api/cover-generate/{variant}/pro/S/a.mkv"),
            )
            .send()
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
    let Resp {
        status,
        headers,
        bytes: made,
        ..
    } = app.get(preview).send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "private, max-age=0, stale-while-revalidate=604800"
    );
    let etag = headers[header::ETAG].clone();
    let Resp {
        status,
        headers,
        bytes: body,
        ..
    } = app
        .get(preview)
        .header(header::IF_NONE_MATCH, etag.clone())
        .send()
        .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "private, max-age=0, stale-while-revalidate=604800"
    );
    assert!(body.is_empty());

    // Embedding a preview: the grid serves those very bytes.
    let Resp { json: staged, .. } = app
        .req(Method::POST, "/api/cover-generate/animated/pro/S/a.mkv")
        .send()
        .await;
    let Resp {
        status,
        bytes: embedded,
        ..
    } = app
        .get(staged["preview_url"].as_str().unwrap())
        .send()
        .await;
    assert_eq!(status, StatusCode::OK);
    let cover = serde_json::json!({ "action": "set", "token": staged["token"] });
    save_video(&app, |_| {}, "preview", cover).await;
    // Until it is copied out, the one made before stands in for it.
    let Resp {
        status,
        headers,
        bytes: body,
        ..
    } = app.get(preview).send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(body, made);
    let mut body = Vec::new();
    let mut new_etag = None;
    for _ in 0..100 {
        // A browser holding the old preview keeps it while it stands in
        // (it is the same file), then gets the new one.
        let Resp {
            status,
            headers,
            bytes: b,
            ..
        } = app
            .get(preview)
            .header(header::IF_NONE_MATCH, etag.clone())
            .send()
            .await;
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
    let Resp {
        status,
        headers,
        bytes: body,
        ..
    } = app.get(preview).send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "private, max-age=0, stale-while-revalidate=604800"
    );
    assert_eq!(body, embedded);
    // Carried over, it is the same file: a browser holding it keeps it.
    let new_etag = new_etag.expect("the extracted preview was served");
    assert_ne!(new_etag, etag);
    let Resp { status, .. } = app
        .get(preview)
        .header(header::IF_NONE_MATCH, new_etag.clone())
        .send()
        .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    let Resp {
        status, headers, ..
    } = app.get("/thumb/pro/S/a.mkv").send().await;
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

    let Resp { body, .. } = app.get("/pro/S").send().await;
    assert!(body.contains(r#"title="Zebra">Zebra</div>"#), "{body}");
    assert!(body.contains(r#"title="b.mp4">b.mp4</div>"#), "{body}");
    assert!(body.contains(r#"title="c.mp4">c.mp4</div>"#), "{body}");

    let Resp { body, .. } = app.get(&view("pro/S/a.mp4")).send().await;
    assert!(body.contains("<title>Zebra · Lewdex</title>"), "{body}");
    assert!(
        body.contains(r#"<span class="here">Zebra</span>"#),
        "{body}"
    );
    assert!(body.contains("a.mp4"), "the file line keeps the file name");
    // More like this cards show titles too, with the studio below.
    let Resp { body, .. } = app.get(&view("pro/S/b.mp4")).send().await;
    assert!(
        body.contains(r#"title="Zebra">Zebra</div><div class="sub">S</div>"#),
        "{body}"
    );
    assert!(body.contains("<title>b.mp4 · Lewdex</title>"), "{body}");

    // Name sorts by title, else file name; Filename by file name only.
    let (seen, _) = all_pages(&app, "/pro/S", "?sort=name").await;
    let in_order = |names: [&str; 3]| names.map(|n| view(&format!("pro/S/{n}.mp4")));
    assert_eq!(seen, in_order(["b", "c", "a"]));
    let (seen, _) = all_pages(&app, "/pro/S", "?sort=name&dir=desc").await;
    assert_eq!(seen, in_order(["a", "c", "b"]));
    let (seen, _) = all_pages(&app, "/pro/S", "?sort=filename").await;
    assert_eq!(seen, in_order(["a", "b", "c"]));
    let Resp { body, .. } = app.get("/pro/S").send().await;
    assert!(
        body.contains(r#"value="filename""#),
        "the sort menu offers it"
    );

    // Search offers both too (it follows the catalogue on its own thread).
    let mut found = Vec::new();
    for _ in 0..500 {
        let Resp { body, .. } = app.get("/search?q=mp4&sort=name").send().await;
        found = cards(&body);
        if found == in_order(["b", "c", "a"]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(found, in_order(["b", "c", "a"]));
    let Resp { body, .. } = app.get("/search?q=mp4&sort=filename").send().await;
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

    let Resp {
        status,
        json: snapshot,
        ..
    } = app.req(Method::POST, run).send().await;
    assert_eq!(status, StatusCode::ACCEPTED, "{snapshot}");
    assert_eq!(task(&snapshot)["triggerable"], true);
    eventually("the backfill", finished).await;
    // The video's still and preview; the placeholder photo can't be decoded.
    let Resp { json: snapshot, .. } = app.req(Method::GET, "/api/status").send().await;
    let t = task(&snapshot);
    assert_eq!(t["detail"], "2 made, 0 already there, 1 failed", "{t}");
    assert_eq!(t["error"], "1 thumbnail could not be made", "{t}");
    for route in ["/thumb", "/preview"] {
        let lookup = app.state.thumbs.lookup(
            &app.media.join("pro/S/a.mkv"),
            app.state.lib.media_file("pro/S/a.mkv").unwrap().2,
            crate::library::Kind::Video,
            if route == "/thumb" {
                crate::meta::model::Picture::Still
            } else {
                crate::meta::model::Picture::Animated
            },
            false,
        );
        assert!(
            matches!(lookup, crate::thumbs::Lookup::Hit(_)),
            "{route}: {lookup:?}"
        );
    }

    // A second run finds them made, and doesn't retry the photo yet.
    let Resp { status, .. } = app.req(Method::POST, run).send().await;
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
        let Resp {
            status,
            headers,
            bytes: body,
            ..
        } = app.get(uri).send().await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(headers[header::CACHE_CONTROL], "private", "{uri}");
        assert_eq!(body.len(), 16, "{uri}");
    }
}
