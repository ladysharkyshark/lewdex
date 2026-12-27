//! Route tests: requests through the router, against a service synced
//! from plain file entries. No real media and no filesystem.

use std::{collections::HashMap, sync::Arc};

use axum::{Router, http::StatusCode};
use vaulttest::{Req, Resp};

use crate::{
    http::access::Principal,
    index::{Direction, FileId, FileRecord, MetaState, SortBy},
    library::Kind,
    meta::model::{Metadata, Snapshot},
    sections::{Sections, Visibility},
    text::SortKey,
    views::PAGE_SIZE,
};

use super::{MAX_FACET_VALUES, Params, marked, routes};
use crate::search::{live::SearchService, query::MAX_QUERY_CHARS};
use crate::testutil::{cards, next_page};

fn library() -> Vec<(&'static str, u64)> {
    let mut files = vec![
        ("pro/Sunset Studio/Talk/jane-doe-interview.mkv", 300),
        ("pro/Sunset Studio/Jane_Doe-Beach.Day.mp4", 900),
        ("pro/Night Owl/John.Doe.City.Lights.webm", 700),
        ("amateur/Ana/Holiday 2024/IMG_0001.jpg", 50),
        ("amateur/Ana/IMG_0002.jpg", 60),
        ("pro/Evil/<script>alert(1)</script> & \"x\".mp4", 10),
    ];
    for i in 0..130 {
        let rel: &'static str = format!("pro/Bulk/clip {i:03}.mp4").leak();
        files.push((rel, i));
    }
    files
}

/// What the metadata store knows: rel to (date added, metadata).
#[derive(Default)]
struct Meta(HashMap<String, (i64, Metadata)>);

impl Meta {
    fn set(&mut self, rel: &str, added: i64, metadata: Metadata) {
        self.0.insert(rel.into(), (added, metadata));
    }

    /// The catalogue's record of a file, as the change feed delivers it.
    fn record(&self, rel: &str, size: u64) -> FileRecord {
        let name = rel.rsplit('/').next().unwrap();
        let (added, meta) = match self.0.get(rel) {
            Some((added, m)) => (
                *added,
                MetaState::Ready(Arc::new(Snapshot {
                    metadata: m.clone(),
                    ..Snapshot::default()
                })),
            ),
            None => (0, MetaState::Pending),
        };
        FileRecord {
            rel: rel.into(),
            kind: Kind::from_path(std::path::Path::new(name)).unwrap(),
            size,
            stamp: None,
            added,
            name_key: SortKey::new(name),
            title_key: FileRecord::title_key_of(&meta),
            still: None,
            meta,
            content: None,
        }
    }

    /// The whole library, with ids in [`library`] order.
    fn load(&self) -> Vec<(FileId, Option<FileRecord>)> {
        (0..)
            .zip(library())
            .map(|(id, (rel, size))| (FileId(id), Some(self.record(rel, size))))
            .collect()
    }
}

const BEACH: &str = "pro/Sunset Studio/Jane_Doe-Beach.Day.mp4";
const BEACH_ID: FileId = FileId(1);

fn meta() -> Meta {
    let mut m = Meta::default();
    m.set(
        BEACH,
        5,
        Metadata {
            title: Some("A Day at the Beach".into()),
            performers: vec!["Jane Doe".into(), "Kim Lee".into()],
            date: Some("2024-06".into()),
            tags: vec!["outdoor".into()],
            description: Some("Waves and sand.".into()),
            ..Metadata::default()
        },
    );
    m
}

fn app() -> (Router, Arc<SearchService>) {
    app_as(vaultauth::fixtures::admin(), Visibility::Users)
}

/// The search routes as `who`, with `pro` visible to `pro` and `amateur`
/// to users.
fn app_as(who: vaultauth::Identity, pro: Visibility) -> (Router, Arc<SearchService>) {
    let search = Arc::new(SearchService::default());
    search.apply(meta().load());
    let tmp = crate::testutil::scratch();
    let sections = Sections::open(
        statedir::StateDir::open(tmp.path()).unwrap(),
        Visibility::Users,
        &["pro", "amateur"],
    )
    .unwrap();
    sections.set("pro", pro).unwrap();
    let principal = Principal::new(who, None, &sections);
    // Without the gates: these tests are about what each principal finds.
    let state = statedir::StateDir::open(tmp.path().join("state")).unwrap();
    let data = crate::open_user_data(&state, 1, crate::userdata::history::Bounds::default());
    let routes = routes(Arc::clone(&search), data.unwrap());
    let router = routes.pages.merge(routes.api).merge(routes.public);
    (router.layer(axum::Extension(principal)), search)
}

#[tokio::test]
async fn hidden_sections_are_never_found_listed_or_counted() {
    let (app, _) = app_as(vaultauth::fixtures::user(1), Visibility::Admins);
    let Resp { body, .. } = Req::get(app.clone(), "/search?q=jane").send().await;
    assert!(cards(&body).is_empty(), "{body}");
    // An amateur file is still found.
    let Resp { body, .. } = Req::get(app.clone(), "/search?q=img").send().await;
    assert_eq!(cards(&body).len(), 2, "{body}");
    assert!(cards(&body).iter().all(|c| c.contains("amateur")));
    // Filters alone don't reach it either.
    let Resp { body, .. } = Req::get(app.clone(), "/search?kind=video").send().await;
    assert!(cards(&body).is_empty(), "{body}");

    let Resp { body, .. } = Req::get(app.clone(), "/search/facets?field=studio")
        .send()
        .await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(v["values"].as_array().unwrap().is_empty(), "{body}");
    let Resp { body, .. } = Req::get(app.clone(), "/api/performers").send().await;
    assert!(!body.contains("Jane") && !body.contains("John"), "{body}");
    assert!(body.contains("Ana"), "{body}");

    // A guest sees only what is open to guests.
    let (app, _) = app_as(vaultauth::fixtures::guest(), Visibility::Guests);
    let Resp { body, .. } = Req::get(app.clone(), "/search?q=img").send().await;
    assert!(cards(&body).is_empty(), "amateur is for users: {body}");
    let Resp { body, .. } = Req::get(app.clone(), "/search?q=jane").send().await;
    assert_eq!(cards(&body).len(), 2, "{body}");
}

#[tokio::test]
async fn empty_query_does_nothing() {
    let (app, _) = app();
    let Resp {
        status,
        content_type: ctype,
        body,
        ..
    } = Req::get(app.clone(), "/search").send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(ctype.unwrap().starts_with("text/html"));
    assert!(body.contains("id=\"search\""));
    assert!(cards(&body).is_empty());
    let Resp { body, .. } = Req::get(app.clone(), "/search?q=+++").send().await;
    assert!(cards(&body).is_empty());
}

#[tokio::test]
async fn finds_highlights_and_escapes() {
    let (app, _) = app();
    let Resp { status, body, .. } = Req::get(app.clone(), "/search?q=jane").send().await;
    assert_eq!(status, StatusCode::OK);
    let found = cards(&body);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(body.contains("<mark>jane</mark>-doe-interview.mkv"));
    // Path-derived studios are searchable and shown.
    assert!(body.contains("Sunset Studio"));

    let Resp { body, .. } = Req::get(app.clone(), "/search?q=script").send().await;
    assert_eq!(cards(&body).len(), 1);
    assert!(!body.contains("<script>alert"));
    assert!(body.contains("&lt;<mark>script</mark>&gt;alert(1)"));
}

#[tokio::test]
async fn query_is_truncated_silently() {
    let (app, _) = app();
    let long = "a".repeat(MAX_QUERY_CHARS + 50);
    let Resp { status, body, .. } = Req::get(app.clone(), &format!("/search?q={long}"))
        .send()
        .await;
    assert_eq!(status, StatusCode::OK);
    let value = format!("value=\"{}\"", "a".repeat(MAX_QUERY_CHARS));
    assert!(body.contains(&value));
    assert!(!body.contains(&"a".repeat(MAX_QUERY_CHARS + 1)));
}

#[tokio::test]
async fn pages_with_cursors_and_fragments() {
    let (app, search) = app();
    let Resp { body: first, .. } = Req::get(app.clone(), "/search?q=clip&sort=name")
        .send()
        .await;
    assert!(first.contains("130 results"));
    let mut seen = cards(&first);
    assert_eq!(seen.len(), PAGE_SIZE);
    let mut next = next_page(&first);
    let mut pages = 1;
    while let Some(href) = next {
        // A file arriving between pages must not cause gaps or duplicates.
        let rel = format!("pro/Bulk/clip 0{pages}a.mp4");
        search.apply(vec![(FileId(1000 + pages), Some(meta().record(&rel, 1)))]);
        let Resp {
            status, body: frag, ..
        } = Req::get(app.clone(), &format!("{href}&partial=1"))
            .send()
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!frag.contains("<html"), "fragment only");
        seen.extend(cards(&frag));
        next = next_page(&frag);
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
    let Resp { status, body, .. } = Req::get(app.clone(), "/search?q=clip&after=zz")
        .send()
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cards(&body).len(), PAGE_SIZE);
}

#[tokio::test]
async fn filters_work_without_a_query() {
    let (app, _) = app();
    let Resp { body, .. } = Req::get(app.clone(), "/search?studio=sunset+studio")
        .send()
        .await;
    assert_eq!(cards(&body).len(), 2);
    let Resp { body, .. } = Req::get(app.clone(), "/search?kind=photo").send().await;
    assert_eq!(cards(&body).len(), 2);
    let Resp { body, .. } = Req::get(app.clone(), "/search?performer=Ana&collection=Holiday+2024")
        .send()
        .await;
    assert_eq!(cards(&body).len(), 1);
    // The panel opens with the picked value and a hidden input for it.
    assert!(body.contains("<details class=\"filters\" id=\"filters\" open"));
    assert!(body.contains("type=\"hidden\" name=\"performer\" value=\"Ana\""));
    // Release dates come from metadata; undated files are left out.
    let Resp { body, .. } = Req::get(app.clone(), "/search?from=2024-06-15&to=2025")
        .send()
        .await;
    assert_eq!(cards(&body).len(), 1);
    let Resp { body, .. } = Req::get(app.clone(), "/search?to=2024-05").send().await;
    assert!(cards(&body).is_empty());
}

#[tokio::test]
async fn facet_suggestions() {
    let (app, _) = app();
    let Resp {
        status,
        content_type: ctype,
        body,
        ..
    } = Req::get(app.clone(), "/search/facets?field=studio&prefix=s")
        .send()
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(ctype.unwrap().starts_with("application/json"));
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["values"][0]["value"], "Sunset Studio");
    assert_eq!(v["values"][0]["count"], 2);
    // Counts follow the query.
    let Resp { body, .. } = Req::get(app.clone(), "/search/facets?field=studio&q=john")
        .send()
        .await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["values"].as_array().unwrap().len(), 1);
    assert_eq!(v["values"][0]["value"], "Night Owl");
    let Resp { status, .. } = Req::get(app.clone(), "/search/facets?field=nope")
        .send()
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn lists_every_performer() {
    let (app, search) = app();
    let Resp {
        status,
        content_type: ctype,
        body,
        ..
    } = Req::get(app.clone(), "/api/performers").send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(ctype.unwrap().starts_with("application/json"));
    // Folder-derived (amateur/Ana) and metadata performers, most common first.
    assert_eq!(
        body,
        r#"{"values":[{"count":2,"value":"Ana"},{"count":1,"value":"Jane Doe"},{"count":1,"value":"Kim Lee"}]}"#
    );
    // Edits show at once.
    let mut m = meta();
    m.set(BEACH, 5, Metadata::default());
    search.apply(vec![(BEACH_ID, Some(m.record(BEACH, 900)))]);
    let Resp { body, .. } = Req::get(app.clone(), "/api/performers").send().await;
    assert_eq!(body, r#"{"values":[{"count":2,"value":"Ana"}]}"#);
}

#[test]
fn params_are_lenient_and_bounded() {
    let p = Params::parse(Some("q=a&q=b&sort=bogus&dir=sideways&kind=x"));
    assert_eq!(p.q, "a");
    assert_eq!(p.sort, SortBy::Relevance);
    assert_eq!(p.dir, Direction::Desc);
    assert_eq!(p.kind, None);
    let p = Params::parse(Some("sort=name"));
    assert_eq!(p.dir, Direction::Asc);
    let many: String = (0..40).map(|i| format!("tag=t{i}&")).collect();
    let p = Params::parse(Some(&format!("{many}tag=t1&performer=+")));
    assert_eq!(p.facets.len(), MAX_FACET_VALUES);
    // Round trip through the query string.
    let p = Params::parse(Some(
        "q=x%20y&sort=size&dir=asc&kind=video&from=2024&tag=a%26b",
    ));
    assert_eq!(Params::parse(Some(&p.to_query(None, true))), p);
    let p = Params::parse(Some(
        "min_duration=1.5&max_duration=600&min_height=720&added_since=2026-12-20T06:00:00%2B02:00",
    ));
    assert_eq!(p.bad, None);
    let empty = Params::parse(Some("min_duration=&max_duration=&min_height=&added_since="));
    assert_eq!(empty, Params::parse(None), "fields left empty");
    assert!(p.min_duration.is_some() && p.added_since.is_some());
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

#[tokio::test]
async fn metadata_is_searched_and_edits_show_at_once() {
    let (app, search) = app();
    // Title (highlighted on the card), tags, metadata performers, description.
    let Resp { body, .. } = Req::get(app.clone(), "/search?q=beach+at").send().await;
    assert!(
        body.contains("A Day <mark>at</mark> the <mark>Beach</mark>"),
        "{body}"
    );
    for q in ["kim+lee", "waves", "tag=outdoor"] {
        let uri = if q.contains('=') {
            format!("/search?{q}")
        } else {
            format!("/search?q={q}")
        };
        let Resp { body, .. } = Req::get(app.clone(), &uri).send().await;
        assert_eq!(cards(&body).len(), 1, "{q}");
    }
    // Metadata performers are facet values; a prefix matches any word.
    let Resp { body, .. } = Req::get(app.clone(), "/search/facets?field=performer&prefix=lee")
        .send()
        .await;
    assert_eq!(body, r#"{"values":[{"count":1,"value":"Kim Lee"}]}"#);

    // An edit: the catalogue announces the changed record.
    let mut m = meta();
    m.set(
        BEACH,
        5,
        Metadata {
            title: Some("Sunrise Swim".into()),
            ..Metadata::default()
        },
    );
    search.apply(vec![(BEACH_ID, Some(m.record(BEACH, 900)))]);
    let Resp { body, .. } = Req::get(app.clone(), "/search?q=swim").send().await;
    assert_eq!(cards(&body).len(), 1);
    let Resp { body, .. } = Req::get(app.clone(), "/search?q=waves").send().await;
    assert!(cards(&body).is_empty());
}

#[tokio::test]
async fn date_added_comes_from_the_store() {
    let (app, _) = app();
    // Only BEACH has a date added (5); everything else is 0.
    let Resp { body, .. } = Req::get(app.clone(), "/search?q=sunset&sort=added&dir=desc")
        .send()
        .await;
    assert!(cards(&body)[0].ends_with("Jane_Doe-Beach.Day.mp4"));
}

#[tokio::test]
async fn the_panel_filters_by_duration_resolution_and_date_added() {
    let (app, _) = app();
    // Only BEACH has been read, and added 5 ns after 1970 began.
    let uri = "/search?q=&min_duration=300&min_height=1000&added_since=2026-12-20&sort=duration";
    let Resp { body, .. } = Req::get(app.clone(), uri).send().await;
    assert!(body.contains("Nothing matches."), "{body}");
    assert!(body.contains("<option value=\"duration\" selected>"));
    assert!(body.contains("<option value=\"300\" selected>5 minutes</option>"));
    // Not one of the choices, but kept.
    assert!(body.contains("<option value=\"1000\" selected>1000p</option>"));
    assert!(body.contains("name=\"added_since\" value=\"2026-12-20\""));
    assert!(body.contains("id=\"filters\" open"));

    let uri = "/search?q=beach&min_duration=&max_duration=&min_height=&added_since=1970-01-01";
    let Resp { body, .. } = Req::get(app, uri).send().await;
    assert_eq!(cards(&body).len(), 1, "{body}");
    // "Load more" keeps the filters.
    let p = Params::parse(Some("q=x&min_duration=90.5&added_since=2026-12-20"));
    assert!(
        p.to_query(None, true)
            .contains("min_duration=90.5&added_since=2026-12-20T00")
    );
}

/// The panel's Beer controls show what the URL asked for, without JS.
#[tokio::test]
async fn form_shows_the_chosen_filters() {
    let (app, _) = app();
    let Resp { body, .. } = Req::get(
        app.clone(),
        "/search?q=doe&sort=size&dir=asc&kind=video&from=2024&performer=Ana",
    )
    .send()
    .await;
    assert!(body.contains("<option value=\"size\" selected>"), "{body}");
    assert!(body.contains("<option value=\"asc\" selected>"), "{body}");
    // Kind: the checked radio sits in its segment.
    assert!(
        body.contains(
            "<input class=\"sr-only\" type=\"radio\" name=\"kind\" value=\"video\" checked>"
        ),
        "{body}"
    );
    assert!(body.contains("name=\"from\" value=\"2024\""), "{body}");
    // A picked value: its hidden input and an input chip that removes it.
    assert!(body.contains("type=\"hidden\" name=\"performer\" value=\"Ana\""));
    assert!(
        body.contains("<button class=\"chip unpick\" type=\"button\" aria-label=\"Remove Ana\"")
    );
    // Suggestions are a Beer menu that only search.js opens.
    assert!(body.contains("data-ui=\"\""));
    assert!(
        body.contains("<menu class=\"suggestions\" id=\"facet-performer-list\" role=\"listbox\"")
    );
}

#[tokio::test]
async fn rendered_fragment_snapshot() {
    let (app, _) = app();
    let Resp { body: frag, .. } = Req::get(app.clone(), "/search?q=doe+city&partial=1")
        .send()
        .await;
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
    assert_eq!(search.apply(meta().load()), 136);
    assert!(matches!(
        search.status(),
        TaskStatus::Finished {
            outcome: Outcome::Ok,
            ..
        }
    ));
    // Nothing changed: no run is recorded.
    assert_eq!(search.apply(Vec::new()), 0);
    assert!(search.detail().unwrap().starts_with("136 files"));
}
