//! Who reaches what, through the real router and `vaultauth`'s layers:
//! strangers get only the login page, users browse, admins also edit and
//! manage, and a real login (no assumed identity) works end to end.

use std::net::SocketAddr;

use axum::{extract::ConnectInfo, http::Method};
use vaultauth::Identity;

use super::*;
use crate::sections::Visibility;
use vaultauth::fixtures::{guest, user};

/// One file in each section, both sections open to users.
fn library() -> TestApp {
    let app = app(&[
        ("pro/S/a.mp4".to_owned(), 3),
        ("amateur/P/b.jpg".to_owned(), 3),
    ]);
    for s in [crate::library::PRO, crate::library::AMATEUR] {
        app.state.sections.set(s, Visibility::Users).unwrap();
    }
    app
}

fn as_(mut app: TestApp, who: Identity) -> TestApp {
    app.identity = Some(who);
    app
}

/// Every page and file route, with a path that exists.
const EVERYTHING: [&str; 13] = [
    "/",
    "/pro",
    "/pro/S",
    "/amateur",
    "/amateur/P",
    "/view/pro/S/a.mp4",
    "/file/pro/S/a.mp4",
    "/download/pro/S/a.mp4",
    "/thumb/amateur/P/b.jpg",
    "/preview/pro/S/a.mp4",
    "/search?q=a",
    "/cover/pro/S/a.mp4",
    "/account",
];

#[tokio::test]
async fn strangers_are_sent_to_log_in_from_everywhere() {
    let app = as_(library(), Identity::Stranger);
    for uri in EVERYTHING {
        let Resp {
            status, location, ..
        } = app.req(Method::GET, uri).send().await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{uri}");
        assert!(
            location.as_deref().unwrap().starts_with("/login"),
            "{uri}: {location:?}"
        );
    }
    let Resp { location, .. } = app.req(Method::GET, "/pro/S?sort=name").send().await;
    assert_eq!(
        location.as_deref(),
        Some("/login?next=%2Fpro%2FS%3Fsort%3Dname")
    );
    let Resp { location, .. } = app.req(Method::GET, "/").send().await;
    assert_eq!(location.as_deref(), Some("/login"));
    for (method, uri) in [
        (Method::GET, "/api/status"),
        (Method::GET, "/api/meta/pro/S/a.mp4"),
        (Method::PUT, "/api/meta/pro/S/a.mp4"),
        (Method::POST, "/api/tasks/rescan/run"),
    ] {
        let Resp { status, .. } = app.req(method.clone(), uri).send().await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
    // Hidden even from the admin pages' existence.
    for uri in ["/admin/users", "/admin/sections"] {
        let Resp { status, .. } = app.req(Method::GET, uri).send().await;
        assert!(
            matches!(status, StatusCode::SEE_OTHER | StatusCode::NOT_FOUND),
            "{uri}: {status}"
        );
    }
}

#[tokio::test]
async fn strangers_see_the_login_page_and_its_stylesheet_and_nothing_else() {
    let app = as_(library(), Identity::Stranger);
    let Resp {
        status, body: html, ..
    } = app.get("/login").send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Log in"), "{html}");
    assert!(
        !html.contains(r#"href="/pro""#),
        "no navigation for strangers"
    );
    assert!(!html.contains("status-button"));
    assert!(!html.contains("Search"));
    assert_eq!(
        app.get("/static/style.css").send().await.status,
        StatusCode::OK
    );
    // The login page is styled by Beer CSS too, and its icon font loads.
    assert!(html.contains(crate::beer::CSS_URL), "{html}");
    let Resp {
        status,
        content_type: ctype,
        ..
    } = app.get(crate::beer::CSS_URL).send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ctype.as_deref(), Some("text/css; charset=utf-8"));
    let font = crate::beer::CSS_URL.replace("beer.min.css", "material-symbols-outlined.woff2");
    let resp = app.get(&font).send().await;
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(resp.content_type.as_deref(), Some("font/woff2"));
}

#[tokio::test]
async fn users_browse_but_neither_edit_nor_manage() {
    let mut app = as_(library(), user(1));
    app.state.policy = Policy { editing: true };
    // `/account` reads the real session, which an assumed identity lacks.
    for uri in EVERYTHING.iter().filter(|u| **u != "/account") {
        let Resp { status, .. } = app.req(Method::GET, uri).send().await;
        assert_ne!(status, StatusCode::SEE_OTHER, "{uri}");
        assert_ne!(status, StatusCode::UNAUTHORIZED, "{uri}");
    }
    let Resp { body: html, .. } = app.get("/").send().await;
    assert!(html.contains(r#"href="/account""#), "{html}");
    assert!(!html.contains(r#"href="/admin/users""#));
    assert!(!html.contains("status-button"), "no task panel for users");
    assert_eq!(
        app.get("/api/status").send().await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app.get("/admin/users").send().await.status,
        StatusCode::NOT_FOUND
    );
    let Resp { status, .. } = app.req(Method::POST, "/api/tasks/rescan/run").send().await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let put = app
        .req(Method::PUT, "/api/meta/pro/S/a.mp4")
        .json(&serde_json::json!({ "metadata": {} }));
    assert_eq!(put.send().await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn admins_get_the_task_panel_and_the_accounts_page() {
    let app = library();
    let Resp { body: html, .. } = app.get("/").send().await;
    assert!(html.contains("status-button"), "{html}");
    assert!(html.contains(r#"href="/admin/users""#));
    assert_eq!(app.get("/api/status").send().await.status, StatusCode::OK);
}

/// A request as a browser sends it, from `peer`, with no assumed identity.
pub(super) fn browser(
    app: &TestApp,
    method: Method,
    uri: &str,
    cookie: Option<&str>,
    peer: &str,
) -> Req {
    let req = app
        .req(method, uri)
        .header(header::HOST, "localhost:3000")
        .header(header::ORIGIN, "http://localhost:3000")
        .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    match cookie {
        Some(c) => req.cookie(c),
        None => req,
    }
}

#[tokio::test]
async fn a_real_first_admin_login_works_end_to_end() {
    let mut app = library();
    app.identity = None;
    let token = app.state.auth.bootstrap_token().unwrap();
    let setup = format!("/setup/{token}");

    // Not from this machine: the link doesn't exist.
    let resp = browser(&app, Method::GET, &setup, None, "192.168.1.9:5000")
        .send()
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    let resp = browser(&app, Method::GET, &setup, None, "127.0.0.1:5000")
        .send()
        .await;
    assert_eq!(resp.status, StatusCode::OK);

    // The form posts without the API's CSRF header; its Origin is checked.
    let form = "username=aya&password=correct+horse&confirm=correct+horse";
    let resp = browser(&app, Method::POST, &setup, None, "127.0.0.1:5000")
        .form(form)
        .send()
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let cookie = resp.cookie(vaultauth::COOKIE).expect("a session cookie");

    let resp = browser(&app, Method::GET, "/", Some(&cookie), "127.0.0.1:5000")
        .send()
        .await;
    assert_eq!(resp.status, StatusCode::OK);
    let html = resp.body;
    assert!(
        html.contains(">aya<"),
        "the header names the account: {html}"
    );
    assert!(
        html.contains("status-button"),
        "the first account is an admin"
    );

    // Logging out ends it.
    let resp = browser(
        &app,
        Method::POST,
        "/logout",
        Some(&cookie),
        "127.0.0.1:5000",
    )
    .send()
    .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let resp = browser(&app, Method::GET, "/", Some(&cookie), "127.0.0.1:5000")
        .send()
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_cross_site_login_form_is_refused() {
    let mut app = library();
    app.identity = None;
    let req = browser(&app, Method::POST, "/login", None, "127.0.0.1:5000")
        .form("username=aya&password=whatever1")
        .header(header::ORIGIN, "https://evil.example");
    assert_eq!(req.send().await.status, StatusCode::FORBIDDEN);
}

/// Every route that shows or names something in `pro`.
const PRO_ROUTES: [&str; 12] = [
    "/pro",
    "/pro/S",
    "/pr%6f/S",
    "/view/pro/S/a.mp4",
    "/file/pro/S/a.mp4",
    "/download/pro/S/a.mp4",
    "/thumb/pro/S/a.mp4",
    "/preview/pro/S/a.mp4",
    "/cover/pro/S/a.mp4",
    "/cover-preview/pro/S/a.mp4",
    "/api/meta/pro/S/a.mp4",
    "/file/%70ro/S/a.mp4",
];

#[tokio::test]
async fn a_hidden_section_is_not_found_on_any_route_for_users_and_guests() {
    let base = library();
    base.state.sections.set("pro", Visibility::Admins).unwrap();
    base.state
        .sections
        .set("amateur", Visibility::Guests)
        .unwrap();
    for who in [user(1), guest()] {
        let mut app = library();
        app.state = base.state.clone();
        app.identity = Some(who.clone());
        for uri in PRO_ROUTES {
            let Resp { status, .. } = app.req(Method::GET, uri).send().await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{who:?} {uri}");
        }
        // The open section works, and nothing in the header or on the home
        // page names the hidden one.
        assert_eq!(
            app.get("/amateur/P").send().await.status,
            StatusCode::OK,
            "{who:?}"
        );
        let Resp { body: html, .. } = app.get("/").send().await;
        assert!(!html.contains(r#"href="/pro""#), "{who:?}: {html}");
        assert!(html.contains(r#"href="/amateur""#), "{who:?}");
    }
    // Admins see everything.
    let mut app = library();
    app.state = base.state.clone();
    for uri in ["/pro/S", "/view/pro/S/a.mp4", "/file/pro/S/a.mp4"] {
        assert_eq!(app.get(uri).send().await.status, StatusCode::OK, "{uri}");
    }
}

#[tokio::test]
async fn guests_only_see_sections_open_to_guests() {
    let app = as_(library(), guest());
    // Open to users, so not to guests.
    for uri in [
        "/amateur",
        "/amateur/P",
        "/thumb/amateur/P/b.jpg",
        "/file/amateur/P/b.jpg",
    ] {
        assert_eq!(
            app.get(uri).send().await.status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    app.state
        .sections
        .set("amateur", Visibility::Guests)
        .unwrap();
    assert_eq!(app.get("/amateur/P").send().await.status, StatusCode::OK);
    assert_eq!(
        app.get("/file/amateur/P/b.jpg").send().await.status,
        StatusCode::OK
    );
    let Resp { body: html, .. } = app.get("/").send().await;
    assert!(html.contains(r#"href="/amateur""#));
    assert!(
        !html.contains(r#"href="/account""#),
        "guests have no account"
    );
}

#[tokio::test]
async fn admins_set_section_visibility_and_nobody_else_can() {
    let app = library();
    let Resp {
        status, body: html, ..
    } = app.get("/admin/sections").send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"value="amateur""#), "{html}");
    let form = |app: &TestApp, section: &str, v: &str| {
        app.req(Method::POST, "/admin/sections")
            .header(header::ORIGIN, "http://localhost")
            .form(&format!("section={section}&visibility={v}"))
    };
    assert_eq!(
        form(&app, "pro", "admins").send().await.status,
        StatusCode::SEE_OTHER
    );
    assert_eq!(app.state.sections.get("pro"), Some(Visibility::Admins));
    assert_eq!(
        form(&app, "nope", "admins").send().await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        form(&app, "pro", "everyone").send().await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let cross = form(&app, "pro", "guests").header(header::ORIGIN, "https://evil.example");
    assert_eq!(cross.send().await.status, StatusCode::FORBIDDEN);
    assert_eq!(app.state.sections.get("pro"), Some(Visibility::Admins));

    for who in [user(1), guest()] {
        let app = as_(library(), who);
        assert_eq!(
            app.get("/admin/sections").send().await.status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            form(&app, "pro", "guests").send().await.status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(app.state.sections.get("pro"), Some(Visibility::Users));
    }
}

#[tokio::test]
async fn a_new_top_level_folder_is_a_section_of_its_own() {
    let app = app(&[
        ("pro/S/a.mp4".to_owned(), 3),
        ("Holiday/Day 1/c.jpg".to_owned(), 3),
    ]);
    // Found at startup, with NEW_SECTION_VISIBILITY (admins by default).
    assert_eq!(app.state.sections.get("Holiday"), Some(Visibility::Admins));
    for uri in [
        "/Holiday",
        "/Holiday/Day%201",
        "/view/Holiday/Day%201/c.jpg",
        "/file/Holiday/Day%201/c.jpg",
    ] {
        assert_eq!(app.get(uri).send().await.status, StatusCode::OK, "{uri}");
    }
    let Resp { body: html, .. } = app.get("/").send().await;
    assert!(html.contains(r#"href="/Holiday""#), "{html}");
    let user = as_(app, user(1));
    assert_eq!(
        user.get("/Holiday/Day%201").send().await.status,
        StatusCode::NOT_FOUND
    );
    user.state
        .sections
        .set("Holiday", Visibility::Users)
        .unwrap();
    assert_eq!(
        user.get("/Holiday/Day%201").send().await.status,
        StatusCode::OK
    );
    let Resp { body: html, .. } = user.get("/").send().await;
    assert!(html.contains(r#"href="/Holiday""#), "{html}");
}
