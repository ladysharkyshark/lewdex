//! `/api/v1`, as another frontend uses it: every list, one file, the
//! user's own, and a real app token end to end.

use serde_json::{Value, json};
use vaultauth::fixtures::{admin, guest, user};

use super::*;
use crate::sections::Visibility;

/// `pro` open to users; `amateur` only to admins.
fn library() -> TestApp {
    let mut app = app(&[
        ("pro/Studio One/first clip.mp4".to_owned(), 1),
        ("pro/Studio One/second clip.mp4".to_owned(), 2),
        ("pro/Studio One/photo.jpg".to_owned(), 3),
        ("pro/Studio One/Sub/third clip.mp4".to_owned(), 4),
        ("amateur/Jane/hidden clip.mp4".to_owned(), 5),
    ]);
    app.state.sections.set("pro", Visibility::Users).unwrap();
    app.identity = Some(user(1));
    app
}

async fn json_of(app: &TestApp, uri: &str) -> Value {
    let r = app.get(uri).send().await;
    assert_eq!(r.status, StatusCode::OK, "{uri}: {}", r.body);
    assert_eq!(r.header(header::CACHE_CONTROL), Some("no-store"), "{uri}");
    r.json
}

async fn post(app: &TestApp, uri: &str, body: Value) -> Resp {
    app.req(Method::POST, uri).json(&body).send().await
}

fn paths(page: &Value) -> Vec<&str> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["path"].as_str().unwrap())
        .collect()
}

const FIRST: &str = "pro/Studio One/first clip.mp4";

#[tokio::test]
async fn me_lists_what_the_user_may_browse() {
    let app = library();
    let me = json_of(&app, "/api/v1/me").await;
    assert_eq!(
        me["sections"],
        json!([{ "path": "pro", "name": "Pro", "icon": "movie" }])
    );
    assert_eq!(me["admin"], false);
    assert_eq!(me["resume"], true);
}

#[tokio::test]
async fn count_covers_only_the_sections_the_viewer_may_see() {
    let mut app = library();
    assert_eq!(json_of(&app, "/api/v1/count").await, json!({ "total": 4 }));
    let r = app.get("/api/v1/count").as_(&guest()).send().await;
    assert_eq!((r.status, &r.json["total"]), (StatusCode::OK, &json!(0)));
    let r = app
        .get("/api/v1/count")
        .as_(&Identity::Stranger)
        .send()
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    app.identity = Some(admin());
    assert_eq!(json_of(&app, "/api/v1/count").await, json!({ "total": 5 }));
}

#[tokio::test]
async fn browsing_gives_folders_and_files_page_by_page() {
    let app = library();
    let page = json_of(&app, "/api/v1/browse/pro/Studio%20One").await;
    assert_eq!(
        paths(&page),
        [
            "pro/Studio One/Sub",
            FIRST,
            "pro/Studio One/photo.jpg",
            "pro/Studio One/second clip.mp4"
        ]
    );
    let (folder, file) = (&page["items"][0], &page["items"][1]);
    assert_eq!(folder["type"], "folder");
    assert_eq!(folder["count"], 1);
    assert_eq!(file["type"], "video");
    assert_eq!(file["title"], "first clip.mp4");
    assert_eq!(file["studios"], json!(["Studio One"]));
    assert_eq!(file["file"], "/file/pro/Studio%20One/first%20clip.mp4");
    assert_eq!(page["next"], Value::Null);
    let file = app.get(file["file"].as_str().unwrap()).send().await;
    assert_eq!(file.status, StatusCode::OK);

    let app = app_of_many(130);
    let (mut seen, mut uri) = (Vec::new(), "/api/v1/browse/pro/S?sort=size".to_owned());
    loop {
        let page = json_of(&app, &uri).await;
        seen.extend(paths(&page).into_iter().map(str::to_owned));
        let Some(next) = page["next"].as_str() else {
            break;
        };
        uri = format!("/api/v1/browse/pro/S?sort=size&after={next}");
    }
    let expected: Vec<_> = (1..=130)
        .rev()
        .map(|i| format!("pro/S/clip {i}.mp4"))
        .collect();
    assert_eq!(seen, expected);
    let r = app.get("/api/v1/browse/pro/S?after=junk").send().await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

fn app_of_many(n: usize) -> TestApp {
    app(&(1..=n)
        .map(|i| (format!("pro/S/clip {i}.mp4"), i))
        .collect::<Vec<_>>())
}

#[tokio::test]
async fn searching_pages_and_filters() {
    let app = app_of_many(130);
    let last = crate::index::FileId(129);
    eventually("the search index", || {
        app.search.read().source.rel(last).is_some()
    })
    .await;
    let (mut seen, mut uri) = (HashSet::new(), "/api/v1/search?q=clip".to_owned());
    loop {
        let page = json_of(&app, &uri).await;
        assert_eq!(page["total"], 130);
        for path in paths(&page) {
            assert!(seen.insert(path.to_owned()), "{path} twice");
        }
        let Some(next) = page["next"].as_str() else {
            break;
        };
        uri = format!("/api/v1/search?q=clip&after={next}");
    }
    assert_eq!(seen.len(), 130);

    let r = app.get("/api/v1/search?q=clip&after=junk").send().await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let none = json_of(&app, "/api/v1/search").await;
    assert_eq!(none, json!({ "total": 0, "items": [], "next": null }));
    for bad in [
        "min_duration=x",
        "max_duration=-1",
        "min_height=1.5",
        "added_since=2026-12-20T06:00:00+02:00",
    ] {
        for uri in ["/api/v1/search?q=clip", "/api/v1/facets?field=studio"] {
            let r = app.get(&format!("{uri}&{bad}")).send().await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{uri} {bad}");
        }
    }
    let since = |t| format!("/api/v1/search?q=clip&sort=duration&added_since={t}");
    let all = json_of(&app, &since("2000-01-01T00:00:00Z")).await;
    assert_eq!(all["total"], 130);
    let none = json_of(&app, &since("9999-01-01T00:00:00Z")).await;
    assert_eq!(none["total"], 0);
    let one_studio = json_of(&app, "/api/v1/search?studio=S&kind=photo").await;
    assert_eq!(one_studio["total"], 0);
    let r = app.get("/api/v1/facets?field=studio").send().await;
    assert_eq!(r.json["values"], json!([{ "value": "S", "count": 130 }]));
}

#[tokio::test]
async fn for_you_pages_through_one_list() {
    let app = app_of_many(30);
    for_you::loaded(&app, 30).await;
    let first = json_of(&app, "/api/v1/for-you").await;
    assert_eq!(first["personal"], false);
    assert_eq!(paths(&first).len(), 24);
    let next = first["next"].as_str().unwrap();
    let second = json_of(&app, &format!("/api/v1/for-you?after={next}")).await;
    assert_eq!(second["restarted"], false);
    assert_eq!(paths(&second).len(), 6);
    assert_eq!(second["next"], Value::Null);
    let again = json_of(&app, "/api/v1/for-you?after=1.24").await;
    assert_eq!(again["restarted"], true);
    assert_eq!(paths(&again), paths(&first));
    let photos = json_of(&app, "/api/v1/for-you?kind=photo").await;
    assert!(paths(&photos).is_empty());
    let r = app.get("/api/v1/for-you?kind=x").send().await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_users_own_lists_follow_what_they_do() {
    let app = library();
    let r = post(
        &app,
        "/api/v1/rating",
        json!({ "path": FIRST, "vote": "like" }),
    )
    .await;
    assert_eq!(r.json["vote"], "like", "{}", r.body);
    let watched = json!({ "path": FIRST, "position": 300, "duration": 1000 });
    let r = post(&app, "/api/v1/watch", watched).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = post(&app, "/api/v1/came", json!({ "path": FIRST })).await;
    assert_eq!(r.json["count"], 1);
    // The catalogue learns the content ID from the pass.
    eventually("the content ID", || {
        let index = app.state.lib.index();
        index.with_files(|t| {
            t.get(t.id_of(FIRST).unwrap())
                .unwrap()
                .content_id()
                .is_some()
        })
    })
    .await;

    let item = json_of(&app, "/api/v1/items/pro/Studio%20One/first%20clip.mp4").await;
    assert_eq!(item["path"], FIRST);
    assert_eq!(item["rating"]["vote"], "like");
    assert_eq!(item["rating"]["likes"], Value::Null, "below the minimum");
    assert_eq!(item["position"], 300.0);
    assert_eq!(item["watched"], false);
    assert!(item["related"].is_array());
    assert_eq!(paths(&json_of(&app, "/api/v1/liked").await), [FIRST]);
    let history = json_of(&app, "/api/v1/history").await;
    assert_eq!(history["items"][0]["item"]["path"], FIRST);
    let log = json_of(&app, "/api/v1/log").await;
    let entry = &log["items"][0];
    assert_eq!(entry["item"]["path"], FIRST);

    // A file the user may no longer see is left out, not leaked.
    app.state.sections.set("pro", Visibility::Admins).unwrap();
    assert!(paths(&json_of(&app, "/api/v1/liked").await).is_empty());
    let hidden = json_of(&app, "/api/v1/history").await;
    assert_eq!(hidden["items"][0]["item"], Value::Null);

    // Entries delete with what the lists say.
    let r = post(
        &app,
        "/api/v1/came/delete",
        json!({ "id": entry["id"], "at": entry["at_ns"] }),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let id = &history["items"][0]["id"];
    let r = post(&app, "/api/v1/history/delete", json!({ "id": id })).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    for uri in ["/api/v1/log", "/api/v1/history"] {
        assert_eq!(json_of(&app, uri).await["items"], json!([]), "{uri}");
    }
}

#[tokio::test]
async fn a_saved_id_finds_the_file_where_the_user_may_see_it() {
    const COPY: &str = "pro/Studio One/copy.mp4";
    const PHOTO: &str = "pro/Studio One/photo.jpg";
    let mut app = app(&[
        ("amateur/Jane/hidden.mp4".to_owned(), 1),
        ("amateur/Jane/original.mp4".to_owned(), 2),
        (COPY.to_owned(), 2),
        (FIRST.to_owned(), 3),
        (PHOTO.to_owned(), 4),
    ]);
    app.state.sections.set("pro", Visibility::Users).unwrap();
    app.identity = Some(user(1));
    let id_of = |rel: &str| {
        let ids = app.state.media_ids.pass();
        ids.ensure(rel, &app.media.join(rel)).unwrap().to_string()
    };
    let get = |id: &str| app.get(&format!("/api/v1/by-id/{id}")).send();
    let hidden = id_of("amateur/Jane/hidden.mp4");
    assert_eq!(get(&hidden).await.status, StatusCode::NOT_FOUND);
    // Of two copies, the one the user may see.
    let id = id_of("amateur/Jane/original.mp4");
    assert_eq!(id_of(COPY), id);
    let r = get(&id).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.json["path"], COPY);
    assert!(r.json["related"].is_array());

    // The same goes for writing by ID.
    let vote = |id: &str| json!({ "id": id, "vote": "like" });
    let watched = |id: &str| json!({ "id": id, "position": 300, "duration": 1000 });
    let r = post(&app, "/api/v1/rating", vote(&id)).await;
    assert_eq!(r.json["vote"], "like", "{}", r.body);
    let r = post(&app, "/api/v1/watch", watched(&id)).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(paths(&json_of(&app, "/api/v1/liked").await), [COPY]);
    let history = json_of(&app, "/api/v1/history").await;
    assert_eq!(history["items"][0]["id"], id);
    let photo = id_of(PHOTO);
    let both = json!({ "id": id, "path": COPY, "vote": "like", "position": 1, "duration": 2 });
    let neither = json!({ "vote": "like", "position": 1, "duration": 2 });
    for (uri, body, status) in [
        ("/api/v1/rating", vote(&hidden), StatusCode::NOT_FOUND),
        ("/api/v1/watch", watched(&hidden), StatusCode::NOT_FOUND),
        ("/api/v1/watch", watched(&photo), StatusCode::NOT_FOUND),
        ("/api/v1/rating", vote("junk"), StatusCode::BAD_REQUEST),
        ("/api/v1/rating", both.clone(), StatusCode::BAD_REQUEST),
        ("/api/v1/watch", both, StatusCode::BAD_REQUEST),
        ("/api/v1/rating", neither.clone(), StatusCode::BAD_REQUEST),
        ("/api/v1/watch", neither, StatusCode::BAD_REQUEST),
    ] {
        let r = post(&app, uri, body.clone()).await;
        assert_eq!(r.status, status, "{uri} {body}");
    }

    let first = json_of(&app, &format!("/api/v1/by-id/{}", id_of(FIRST))).await;
    assert_eq!(first["path"], FIRST);
    for unknown in ["0123456789abcdef0123456789abcdef", "junk"] {
        assert_eq!(
            get(unknown).await.status,
            StatusCode::NOT_FOUND,
            "{unknown}"
        );
    }
}

#[tokio::test]
async fn hidden_sections_guests_and_strangers() {
    let app = library();
    for uri in [
        "/api/v1/browse/amateur",
        "/api/v1/browse/amateur/Jane",
        "/api/v1/items/amateur/Jane/hidden%20clip.mp4",
        "/api/v1/items/pro/missing.mp4",
        "/api/v1/nope",
    ] {
        let r = app.get(uri).send().await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(r.json["error"], "not found", "{uri}");
    }
    let last = crate::index::FileId(4);
    eventually("the search index", || {
        app.search.read().source.rel(last).is_some()
    })
    .await;
    let found = json_of(&app, "/api/v1/search?q=clip").await;
    assert_eq!(found["total"], 3, "{found}");

    for uri in ["/api/v1/me", "/api/v1/search?q=clip", "/api/v1/browse/pro"] {
        let r = app.get(uri).as_(&Identity::Stranger).send().await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{uri}");
    }
    let me = app.get("/api/v1/me").as_(&guest()).send().await.json;
    assert_eq!(
        (&me["username"], &me["resume"]),
        (&Value::Null, &Value::Null)
    );
    for uri in ["/api/v1/liked", "/api/v1/history", "/api/v1/log"] {
        let r = app.get(uri).as_(&guest()).send().await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{uri}");
    }
}

/// The first admin's session cookie, by the real setup form.
async fn sign_up(app: &TestApp) -> String {
    let setup = format!("/setup/{}", app.state.auth.bootstrap_token().unwrap());
    access::browser(app, Method::POST, &setup, None, "127.0.0.1:5000")
        .form("username=aya&password=correct+horse&confirm=correct+horse")
        .send()
        .await
        .cookie(vaultauth::COOKIE)
        .unwrap()
}

#[tokio::test]
async fn a_web_app_elsewhere_works_with_a_token_and_only_with_one() {
    let mut app = library();
    app.identity = None;
    let cookie = sign_up(&app).await;
    let page = access::browser(
        &app,
        Method::POST,
        "/account/tokens",
        Some(&cookie),
        "127.0.0.1:5000",
    )
    .form("label=App&days=30")
    .send()
    .await
    .body;
    let start = page.find("id=\"token\" value=\"").unwrap() + "id=\"token\" value=\"".len();
    let token = &page[start..start + page[start..].find('"').unwrap()];

    let origin = "https://app.example";
    let from_app = |method, uri: &str, token: &str| {
        app.req(method, uri)
            .header(header::ORIGIN, origin)
            .header("sec-fetch-site", "cross-site")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
    };
    let allowed = |r: &Resp| r.header(header::ACCESS_CONTROL_ALLOW_ORIGIN) == Some(origin);

    let preflight = app
        .req(Method::OPTIONS, "/api/v1/rating")
        .header(header::ORIGIN, origin)
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
        .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
        .send()
        .await;
    assert!(preflight.status.is_success() && allowed(&preflight));
    let me = from_app(Method::GET, "/api/v1/me", token).send().await;
    assert_eq!(me.json["username"], "aya", "{}", me.body);
    assert!(allowed(&me));
    let r = from_app(Method::POST, "/api/v1/rating", token)
        .json(&json!({ "path": FIRST, "vote": "like" }))
        .send()
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = from_app(
        Method::GET,
        "/file/pro/Studio%20One/first%20clip.mp4",
        token,
    )
    .header(header::RANGE, "bytes=0-0")
    .send()
    .await;
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);
    assert!(allowed(&r));
    let item = "/api/v1/items/pro/Studio%20One/first%20clip.mp4";
    let item = from_app(Method::GET, item, token).send().await.json;
    let signed = item["signed_file"].as_str().unwrap();
    let r = app.get(signed).send().await;
    assert_eq!(r.status, StatusCode::OK, "a player without the token");
    let bad = from_app(Method::GET, "/api/v1/me", "wrong").send().await;
    assert_eq!(bad.status, StatusCode::UNAUTHORIZED);
    assert!(allowed(&bad), "the app can read why");

    // The browser's own login is of no use to another origin.
    let r = app
        .get("/api/v1/me")
        .cookie(&cookie)
        .header(header::ORIGIN, origin)
        .send()
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.header(header::ACCESS_CONTROL_ALLOW_ORIGIN), None);
    for r in [&me, &preflight, &r] {
        assert_eq!(r.header(header::ACCESS_CONTROL_ALLOW_CREDENTIALS), None);
    }
}
