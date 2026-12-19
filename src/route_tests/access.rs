//! Who reaches what, through the real router and `vaultauth`'s layers:
//! strangers get only the login page, users browse, admins also edit and
//! manage, and a real login (no assumed identity) works end to end.

use std::net::SocketAddr;

use axum::{extract::ConnectInfo, http::Method};
use vaultauth::Identity;

use super::*;
use crate::{meta::auth::CSRF_HEADER, sections::Visibility, testutil::member};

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

async fn status_of(app: &TestApp, method: Method, uri: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(CSRF_HEADER, "1")
        .body(Body::empty())
        .unwrap();
    let resp = call(app, req).await;
    let status = resp.status();
    let location = resp
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    (status, location)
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
        let (status, location) = status_of(&app, Method::GET, uri).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{uri}");
        assert!(location.starts_with("/login"), "{uri}: {location}");
    }
    let (_, location) = status_of(&app, Method::GET, "/pro/S?sort=name").await;
    assert_eq!(location, "/login?next=%2Fpro%2FS%3Fsort%3Dname");
    let (_, location) = status_of(&app, Method::GET, "/").await;
    assert_eq!(location, "/login");
    for (method, uri) in [
        (Method::GET, "/api/status"),
        (Method::GET, "/api/meta/pro/S/a.mp4"),
        (Method::PUT, "/api/meta/pro/S/a.mp4"),
        (Method::POST, "/api/tasks/rescan/run"),
    ] {
        let (status, _) = status_of(&app, method.clone(), uri).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
    // Hidden even from the admin pages' existence.
    let (status, _) = status_of(&app, Method::GET, "/admin/users").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn strangers_see_the_login_page_and_its_stylesheet_and_nothing_else() {
    let app = as_(library(), Identity::Stranger);
    let (status, html, _) = get(&app, "/login").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Log in"), "{html}");
    assert!(
        !html.contains(r#"href="/pro""#),
        "no navigation for strangers"
    );
    assert!(!html.contains("status-button"));
    assert!(!html.contains("Search"));
    assert_eq!(get(&app, "/static/style.css").await.0, StatusCode::OK);
    // The login page is styled by Beer CSS too, and its icon font loads.
    assert!(html.contains(crate::beer::CSS_URL), "{html}");
    let (status, _, ctype) = get(&app, crate::beer::CSS_URL).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ctype.as_deref(), Some("text/css; charset=utf-8"));
    let font = crate::beer::CSS_URL.replace("beer.min.css", "material-symbols-outlined.woff2");
    let req = Request::get(&font)
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    let resp = call(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "font/woff2");
}

#[tokio::test]
async fn users_browse_but_neither_edit_nor_manage() {
    let mut app = as_(library(), member(false));
    app.state.policy = Policy { editing: true };
    // `/account` reads the real session, which an assumed identity lacks.
    for uri in EVERYTHING.iter().filter(|u| **u != "/account") {
        let (status, _) = status_of(&app, Method::GET, uri).await;
        assert_ne!(status, StatusCode::SEE_OTHER, "{uri}");
        assert_ne!(status, StatusCode::UNAUTHORIZED, "{uri}");
    }
    let (_, html, _) = get(&app, "/").await;
    assert!(html.contains(r#"href="/account""#), "{html}");
    assert!(!html.contains(r#"href="/admin/users""#));
    assert!(!html.contains("status-button"), "no task panel for users");
    assert_eq!(get(&app, "/api/status").await.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&app, "/admin/users").await.0, StatusCode::NOT_FOUND);
    let (status, _) = status_of(&app, Method::POST, "/api/tasks/rescan/run").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let req = Request::put("/api/meta/pro/S/a.mp4")
        .header(header::HOST, "localhost")
        .header(CSRF_HEADER, "1")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"metadata":{}}"#))
        .unwrap();
    assert_eq!(call(&app, req).await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn admins_get_the_task_panel_and_the_accounts_page() {
    let app = library();
    let (_, html, _) = get(&app, "/").await;
    assert!(html.contains("status-button"), "{html}");
    assert!(html.contains(r#"href="/admin/users""#));
    assert_eq!(get(&app, "/api/status").await.0, StatusCode::OK);
}

/// A request as a browser sends it, from `peer`, with no assumed identity.
fn browser(
    method: Method,
    uri: &str,
    cookie: Option<&str>,
    form: Option<&str>,
    peer: &str,
) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost:3000")
        .header(header::ORIGIN, "http://localhost:3000");
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    if form.is_some() {
        b = b.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    }
    let mut req = b.body(Body::from(form.unwrap_or("").to_owned())).unwrap();
    let peer: SocketAddr = peer.parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(peer));
    req
}

fn cookie_of(resp: &axum::response::Response) -> Option<String> {
    resp.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap())
        .find(|v| v.starts_with(vaultauth::COOKIE) && !v.contains("Max-Age=0"))
        .map(|v| v.split(';').next().unwrap().to_owned())
}

#[tokio::test]
async fn a_real_first_admin_login_works_end_to_end() {
    let mut app = library();
    app.identity = None;
    let token = app.state.auth.bootstrap_token().unwrap();
    let setup = format!("/setup/{token}");

    // Not from this machine: the link doesn't exist.
    let resp = call(
        &app,
        browser(Method::GET, &setup, None, None, "192.168.1.9:5000"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let resp = call(
        &app,
        browser(Method::GET, &setup, None, None, "127.0.0.1:5000"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    // The form posts without the API's CSRF header; its Origin is checked.
    let form = "username=aya&password=correct+horse&confirm=correct+horse";
    let resp = call(
        &app,
        browser(Method::POST, &setup, None, Some(form), "127.0.0.1:5000"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let cookie = cookie_of(&resp).expect("a session cookie");

    let resp = call(
        &app,
        browser(Method::GET, "/", Some(&cookie), None, "127.0.0.1:5000"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        html.contains(">aya<"),
        "the header names the account: {html}"
    );
    assert!(
        html.contains("status-button"),
        "the first account is an admin"
    );

    // Logging out ends it.
    let resp = call(
        &app,
        browser(
            Method::POST,
            "/logout",
            Some(&cookie),
            None,
            "127.0.0.1:5000",
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let resp = call(
        &app,
        browser(Method::GET, "/", Some(&cookie), None, "127.0.0.1:5000"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_cross_site_login_form_is_refused() {
    let mut app = library();
    app.identity = None;
    let mut req = browser(
        Method::POST,
        "/login",
        None,
        Some("username=aya&password=whatever1"),
        "127.0.0.1:5000",
    );
    req.headers_mut()
        .insert(header::ORIGIN, "https://evil.example".parse().unwrap());
    assert_eq!(call(&app, req).await.status(), StatusCode::FORBIDDEN);
}

fn guest() -> Identity {
    Identity::Guest {
        pass: vaultauth::PassId::test("p"),
    }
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
    for who in [member(false), guest()] {
        let mut app = library();
        app.state = base.state.clone();
        app.identity = Some(who.clone());
        for uri in PRO_ROUTES {
            let (status, _) = status_of(&app, Method::GET, uri).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{who:?} {uri}");
        }
        // The open section works, and nothing in the header or on the home
        // page names the hidden one.
        assert_eq!(get(&app, "/amateur/P").await.0, StatusCode::OK, "{who:?}");
        let (_, html, _) = get(&app, "/").await;
        assert!(!html.contains(r#"href="/pro""#), "{who:?}: {html}");
        assert!(html.contains(r#"href="/amateur""#), "{who:?}");
    }
    // Admins see everything.
    let mut app = library();
    app.state = base.state.clone();
    for uri in ["/pro/S", "/view/pro/S/a.mp4", "/file/pro/S/a.mp4"] {
        assert_eq!(get(&app, uri).await.0, StatusCode::OK, "{uri}");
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
        assert_eq!(get(&app, uri).await.0, StatusCode::NOT_FOUND, "{uri}");
    }
    app.state
        .sections
        .set("amateur", Visibility::Guests)
        .unwrap();
    assert_eq!(get(&app, "/amateur/P").await.0, StatusCode::OK);
    assert_eq!(get(&app, "/file/amateur/P/b.jpg").await.0, StatusCode::OK);
    let (_, html, _) = get(&app, "/").await;
    assert!(html.contains(r#"href="/amateur""#));
    assert!(
        !html.contains(r#"href="/account""#),
        "guests have no account"
    );
}

#[tokio::test]
async fn admins_set_section_visibility_and_nobody_else_can() {
    let app = library();
    let (status, html, _) = get(&app, "/admin/sections").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"value="amateur""#), "{html}");
    let form = |section: &str, v: &str| {
        Request::post("/admin/sections")
            .header(header::HOST, "localhost")
            .header(header::ORIGIN, "http://localhost")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("section={section}&visibility={v}")))
            .unwrap()
    };
    assert_eq!(
        call(&app, form("pro", "admins")).await.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(app.state.sections.get("pro"), Visibility::Admins);
    assert_eq!(
        call(&app, form("nope", "admins")).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(&app, form("pro", "everyone")).await.status(),
        StatusCode::BAD_REQUEST
    );
    let mut cross = form("pro", "guests");
    cross
        .headers_mut()
        .insert(header::ORIGIN, "https://evil.example".parse().unwrap());
    assert_eq!(call(&app, cross).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(app.state.sections.get("pro"), Visibility::Admins);

    for who in [member(false), guest()] {
        let app = as_(library(), who);
        assert_eq!(get(&app, "/admin/sections").await.0, StatusCode::NOT_FOUND);
        assert_eq!(
            call(&app, form("pro", "guests")).await.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(app.state.sections.get("pro"), Visibility::Users);
    }
}
