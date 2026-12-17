//! Route tests: `Router::oneshot` against a service synced from plain file
//! entries. No real media and no filesystem.

use std::{path::PathBuf, sync::Arc};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use tower::ServiceExt;

use crate::library::{FileEntry, Kind};

use super::{MAX_FACET_VALUES, PAGE_SIZE, Params, marked, router};
use crate::search::{
    live::{SearchService, path_parts},
    query::MAX_QUERY_CHARS,
    sort::{Dir, SortBy},
};

fn entry(rel: &str, size: u64) -> (PathBuf, FileEntry) {
    let name = rel.rsplit('/').next().unwrap().to_owned();
    (
        PathBuf::from("/nonexistent").join(rel),
        FileEntry {
            kind: Kind::from_path(std::path::Path::new(&name)).unwrap(),
            name,
            rel: rel.into(),
            size,
            stamp: None,
        },
    )
}

fn library() -> Vec<(PathBuf, FileEntry)> {
    let mut files = vec![
        entry("pro/Sunset Studio/Talk/jane-doe-interview.mkv", 300),
        entry("pro/Sunset Studio/Jane_Doe-Beach.Day.mp4", 900),
        entry("pro/Night Owl/John.Doe.City.Lights.webm", 700),
        entry("amateur/Ana/Holiday 2024/IMG_0001.jpg", 50),
        entry("amateur/Ana/IMG_0002.jpg", 60),
        entry("pro/Evil/<script>alert(1)</script> & \"x\".mp4", 10),
    ];
    for i in 0..130 {
        files.push(entry(&format!("pro/Bulk/clip {i:03}.mp4"), i));
    }
    files
}

fn app() -> (Router, Arc<SearchService>) {
    let search = Arc::new(SearchService::default());
    search.sync(library());
    (router(Arc::clone(&search)), search)
}

async fn get(app: &Router, uri: &str) -> (StatusCode, String, String) {
    let resp = app
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let ctype = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, ctype, String::from_utf8(body.to_vec()).unwrap())
}

fn cards(html: &str) -> Vec<String> {
    html.split("<a class=\"card\" href=\"")
        .skip(1)
        .map(|s| s.split('"').next().unwrap().to_owned())
        .collect()
}

fn next_link(html: &str) -> Option<String> {
    let i = html.find("data-next href=\"")?;
    let href = html[i + 16..].split('"').next()?;
    Some(href.replace("&amp;", "&"))
}

#[tokio::test]
async fn empty_query_does_nothing() {
    let (app, _) = app();
    let (status, ctype, body) = get(&app, "/search").await;
    assert_eq!(status, StatusCode::OK);
    assert!(ctype.starts_with("text/html"));
    assert!(body.contains("id=\"search\""));
    assert!(cards(&body).is_empty());
    let (_, _, body) = get(&app, "/search?q=+++").await;
    assert!(cards(&body).is_empty());
}

#[tokio::test]
async fn finds_highlights_and_escapes() {
    let (app, _) = app();
    let (status, _, body) = get(&app, "/search?q=jane").await;
    assert_eq!(status, StatusCode::OK);
    let found = cards(&body);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(body.contains("<mark>jane</mark>-doe-interview.mkv"));
    // Path-derived studios are searchable and shown.
    assert!(body.contains("Sunset Studio"));

    let (_, _, body) = get(&app, "/search?q=script").await;
    assert_eq!(cards(&body).len(), 1);
    assert!(!body.contains("<script>alert"));
    assert!(body.contains("&lt;<mark>script</mark>&gt;alert(1)"));
}

#[tokio::test]
async fn query_is_truncated_silently() {
    let (app, _) = app();
    let long = "a".repeat(MAX_QUERY_CHARS + 50);
    let (status, _, body) = get(&app, &format!("/search?q={long}")).await;
    assert_eq!(status, StatusCode::OK);
    let value = format!("value=\"{}\"", "a".repeat(MAX_QUERY_CHARS));
    assert!(body.contains(&value));
    assert!(!body.contains(&"a".repeat(MAX_QUERY_CHARS + 1)));
}

#[tokio::test]
async fn pages_with_cursors_and_fragments() {
    let (app, search) = app();
    let (_, _, first) = get(&app, "/search?q=clip&sort=name").await;
    assert!(first.contains("130 results"));
    let mut seen = cards(&first);
    assert_eq!(seen.len(), PAGE_SIZE);
    let mut next = next_link(&first);
    let mut pages = 1;
    while let Some(href) = next {
        // A file arriving between pages must not cause gaps or duplicates.
        let mut files = library();
        files.push(entry(&format!("pro/Bulk/clip 0{pages}a.mp4"), 1));
        search.sync(files);
        let (status, _, frag) = get(&app, &format!("{href}&partial=1")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!frag.contains("<html"), "fragment only");
        seen.extend(cards(&frag));
        next = next_link(&frag);
        pages += 1;
    }
    assert_eq!(pages, 3);
    let originals: Vec<_> = seen.iter().filter(|c| !c.contains("a.mp4")).collect();
    assert_eq!(originals.len(), 130);
    let mut dedup = seen.clone();
    dedup.sort();
    dedup.dedup();
    assert_eq!(dedup.len(), seen.len());
    // Names in natural order.
    assert!(seen[0].ends_with("clip%20000.mp4"), "{}", seen[0]);
}

#[tokio::test]
async fn bad_cursors_restart_from_the_top() {
    let (app, _) = app();
    let (status, _, body) = get(&app, "/search?q=clip&after=zz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cards(&body).len(), PAGE_SIZE);
}

#[tokio::test]
async fn filters_work_without_a_query() {
    let (app, _) = app();
    let (_, _, body) = get(&app, "/search?studio=sunset+studio").await;
    assert_eq!(cards(&body).len(), 2);
    let (_, _, body) = get(&app, "/search?kind=photo").await;
    assert_eq!(cards(&body).len(), 2);
    let (_, _, body) = get(&app, "/search?performer=Ana&collection=Holiday+2024").await;
    assert_eq!(cards(&body).len(), 1);
    // The panel opens with the picked value and a hidden input for it.
    assert!(body.contains("<details class=\"filters\" id=\"filters\" open"));
    assert!(body.contains("type=\"hidden\" name=\"performer\" value=\"Ana\""));
    // Release dates come with the metadata store; until then a date filter
    // matches nothing, because undated files are excluded.
    let (_, _, body) = get(&app, "/search?from=2020").await;
    assert!(cards(&body).is_empty());
}

#[tokio::test]
async fn facet_suggestions() {
    let (app, _) = app();
    let (status, ctype, body) = get(&app, "/search/facets?field=studio&prefix=s").await;
    assert_eq!(status, StatusCode::OK);
    assert!(ctype.starts_with("application/json"));
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["values"][0]["value"], "Sunset Studio");
    assert_eq!(v["values"][0]["count"], 2);
    // Counts follow the query.
    let (_, _, body) = get(&app, "/search/facets?field=studio&q=john").await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["values"].as_array().unwrap().len(), 1);
    assert_eq!(v["values"][0]["value"], "Night Owl");
    let (status, _, _) = get(&app, "/search/facets?field=nope").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn static_assets_are_served() {
    let (app, _) = app();
    for (path, ctype) in [
        ("/static/search.js", "text/javascript"),
        ("/static/scroll.js", "text/javascript"),
        ("/static/search.css", "text/css"),
        (
            "/static/vendor/air-datepicker/air-datepicker.js",
            "text/javascript",
        ),
        (
            "/static/vendor/air-datepicker/air-datepicker.css",
            "text/css",
        ),
    ] {
        let (status, got, body) = get(&app, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(got.starts_with(ctype), "{path}: {got}");
        assert!(!body.is_empty());
    }
}

#[test]
fn params_are_lenient_and_bounded() {
    let p = Params::parse(Some("q=a&q=b&sort=bogus&dir=sideways&kind=x"));
    assert_eq!(p.q, "a");
    assert_eq!(p.sort, SortBy::Relevance);
    assert_eq!(p.dir, Dir::Desc);
    assert_eq!(p.kind, None);
    let p = Params::parse(Some("sort=name"));
    assert_eq!(p.dir, Dir::Asc);
    let many: String = (0..40).map(|i| format!("tag=t{i}&")).collect();
    let p = Params::parse(Some(&format!("{many}tag=t1&performer=+")));
    assert_eq!(p.facets.len(), MAX_FACET_VALUES);
    // Round trip through the query string.
    let p = Params::parse(Some(
        "q=x%20y&sort=size&dir=asc&kind=video&from=2024&tag=a%26b",
    ));
    assert_eq!(Params::parse(Some(&p.to_query(None, true))), p);
}

#[test]
fn marks_only_valid_spans() {
    use std::ops::Range;
    let render = |t: &str, s: &[Range<usize>]| marked(t, s).into_string();
    assert_eq!(
        render("<b>é</b>", &[Range { start: 3, end: 5 }]),
        "&lt;b&gt;<mark>é</mark>&lt;/b&gt;"
    );
    // Overlapping, out-of-range and mid-character spans are skipped.
    assert_eq!(render("abc", &[0..2, 1..3]), "<mark>ab</mark>c");
    assert_eq!(render("abc", &[Range { start: 2, end: 9 }]), "abc");
    assert_eq!(render("é", &[Range { start: 0, end: 1 }]), "é");
}

#[test]
fn path_attributes() {
    assert_eq!(
        path_parts("pro/A/B/f.mp4"),
        (vec!["A", "B"], vec![], vec![])
    );
    assert_eq!(
        path_parts("amateur/P/C1/C2/f.jpg"),
        (vec![], vec!["P"], vec!["C1", "C2"])
    );
    assert_eq!(path_parts("amateur/f.jpg"), (vec![], vec![], vec![]));
    assert_eq!(path_parts("f.jpg"), (vec![], vec![], vec![]));
}

#[tokio::test]
async fn rendered_fragment_snapshot() {
    let (app, _) = app();
    let (_, _, frag) = get(&app, "/search?q=doe+city&partial=1").await;
    insta::assert_snapshot!(frag.replace("><", ">\n<"));
}

#[test]
fn reports_sync_status() {
    use crate::{
        clock::ManualClock,
        tasks::{BackgroundTask, Outcome, TaskStatus},
    };
    let search = SearchService::new(Arc::new(ManualClock::at_secs(100)));
    assert_eq!(search.status(), TaskStatus::Idle);
    assert_eq!(search.sync(library()), 136);
    assert!(matches!(
        search.status(),
        TaskStatus::Finished {
            outcome: Outcome::Ok,
            ..
        }
    ));
    // Nothing changed: no run is recorded.
    assert_eq!(search.sync(library()), 0);
    assert!(search.detail().unwrap().starts_with("136 files"));
}
