//! Guest passes and media gating through the real router (#43, #44): what a
//! guest reaches, that downloads need an account, and that a signed media
//! link opens exactly one file for anyone holding it.

use axum::http::Method;
use vaultauth::{Identity, Role, UserId};

use crate::sections::Visibility;

use super::*;
use crate::{meta::auth::CSRF_HEADER, testutil::member};

fn library() -> TestApp {
    open_to_guests(app(&[
        ("pro/S/a.mp4".to_owned(), 3),
        ("pro/S/other.mp4".to_owned(), 3),
        ("amateur/P/b.jpg".to_owned(), 3),
    ]))
}

/// Fresh state shows sections to admins only; these tests open both.
fn open_to_guests(app: TestApp) -> TestApp {
    for s in [crate::library::PRO, crate::library::AMATEUR] {
        app.state.sections.set(s, Visibility::Guests).unwrap();
    }
    app
}

/// Sends a request with `cookie` and no assumed identity: the cookie
/// decides who it comes from.
async fn with_cookie(
    app: &TestApp,
    method: Method,
    uri: &str,
    cookie: Option<&str>,
) -> axum::response::Response {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(CSRF_HEADER, "1");
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    assert!(app.identity.is_none(), "the cookie must decide");
    call(app, b.body(Body::empty()).unwrap()).await
}

async fn body_of(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Opens a fresh pass's link and returns the guest cookie it sets.
async fn guest_cookie(app: &TestApp) -> String {
    let issued = app
        .state
        .auth
        .passes()
        .issue("test", std::time::Duration::from_secs(3600))
        .unwrap();
    let resp = with_cookie(app, Method::GET, &issued.link(), None).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers()[header::LOCATION], "/");
    resp.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap())
        .find(|v| v.starts_with(vaultauth::GUEST_COOKIE))
        .expect("a guest cookie")
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

/// Every page and media route a guest may use, with a path that exists.
const GUEST_ROUTES: [&str; 11] = [
    "/",
    "/pro",
    "/pro/S",
    "/amateur/P",
    "/view/pro/S/a.mp4",
    "/file/pro/S/a.mp4",
    "/thumb/amateur/P/b.jpg",
    "/preview/pro/S/a.mp4",
    "/cover/pro/S/a.mp4",
    "/search?q=a",
    "/api/performers",
];

#[tokio::test]
async fn guests_browse_stream_and_search_but_never_download_or_share() {
    let mut app = library();
    app.identity = None;
    let guest = guest_cookie(&app).await;
    for uri in GUEST_ROUTES {
        let status = with_cookie(&app, Method::GET, uri, Some(&guest))
            .await
            .status();
        assert_ne!(status, StatusCode::SEE_OTHER, "{uri}");
        assert_ne!(status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_ne!(status, StatusCode::FORBIDDEN, "{uri}");
    }
    let resp = with_cookie(&app, Method::GET, "/file/pro/S/a.mp4", Some(&guest)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "private");

    for (method, uri, want) in [
        (Method::GET, "/download/pro/S/a.mp4", StatusCode::FORBIDDEN),
        (Method::HEAD, "/download/pro/S/a.mp4", StatusCode::FORBIDDEN),
        (Method::GET, "/share/pro/S/a.mp4", StatusCode::NOT_FOUND),
        (Method::GET, "/admin/passes", StatusCode::NOT_FOUND),
        (Method::GET, "/admin/users", StatusCode::NOT_FOUND),
        (Method::GET, "/api/status", StatusCode::NOT_FOUND),
    ] {
        let status = with_cookie(&app, method.clone(), uri, Some(&guest))
            .await
            .status();
        assert_eq!(status, want, "{method} {uri}");
    }
    let req = Request::put("/api/meta/pro/S/a.mp4")
        .header(header::HOST, "localhost")
        .header(header::COOKIE, &guest)
        .header(CSRF_HEADER, "1")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"metadata":{}}"#))
        .unwrap();
    assert_eq!(
        call(&app, req).await.status(),
        StatusCode::FORBIDDEN,
        "no edits"
    );
    let page =
        body_of(with_cookie(&app, Method::GET, "/view/pro/S/a.mp4", Some(&guest)).await).await;
    assert!(!page.contains("/download/"), "no download button: {page}");
    assert!(!page.contains("/share/"), "no share button");
}

#[tokio::test]
async fn revoking_a_pass_shuts_its_guests_out() {
    let mut app = library();
    app.identity = None;
    let guest = guest_cookie(&app).await;
    let id = app.state.auth.passes().live()[0].id.clone();
    assert!(app.state.auth.passes().revoke(id.as_str()).unwrap());
    for uri in GUEST_ROUTES {
        let status = with_cookie(&app, Method::GET, uri, Some(&guest))
            .await
            .status();
        assert!(
            matches!(status, StatusCode::SEE_OTHER | StatusCode::UNAUTHORIZED),
            "{uri}: {status}"
        );
    }
}

#[tokio::test]
async fn strangers_reach_pass_links_and_robots_txt_but_no_media() {
    let mut app = library();
    app.identity = None;
    let resp = with_cookie(&app, Method::GET, "/pass/nope/nope", None).await;
    assert_eq!(
        resp.status(),
        StatusCode::NOT_FOUND,
        "the page, not a login redirect"
    );
    let resp = with_cookie(&app, Method::GET, "/robots.txt", None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    for uri in [
        "/file/pro/S/a.mp4",
        "/thumb/amateur/P/b.jpg",
        "/preview/pro/S/a.mp4",
        "/cover/pro/S/a.mp4",
        "/cover-preview/pro/S/a.mp4",
        "/download/pro/S/a.mp4",
        "/share/pro/S/a.mp4",
    ] {
        let resp = with_cookie(&app, Method::GET, uri, None).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER, "{uri}");
    }
}

#[tokio::test]
async fn users_and_admins_download() {
    for who in [member(true), member(false)] {
        let mut app = library();
        app.identity = Some(who.clone());
        let (status, headers, _) = get_bytes(&app, "/download/pro/S/a.mp4").await;
        assert_eq!(status, StatusCode::OK, "{who:?}");
        assert!(
            headers[header::CONTENT_DISPOSITION]
                .to_str()
                .unwrap()
                .starts_with("attachment"),
        );
    }
}

/// A real (non-admin) account, and the app answering as it.
fn as_new_user(mut app: TestApp) -> (TestApp, UserId) {
    app.state
        .auth
        .users()
        .create_first_admin("admin", "unused".into())
        .unwrap();
    let (id, _) = app
        .state
        .auth
        .users()
        .create("friend", Role::User, std::time::Duration::from_secs(3600))
        .unwrap();
    app.identity = Some(Identity::User {
        id: id.clone(),
        admin: false,
    });
    (app, id)
}

/// The signed link the share page hands out for `rel`.
async fn share(app: &TestApp, rel: &str) -> String {
    let (status, html, _) = get(app, &views::url("/share", rel)).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let start = html.find("href=\"/file/").expect("the link is shown") + 6;
    let end = start + html[start..].find('"').unwrap();
    html[start..end].replace("&amp;", "&")
}

#[tokio::test]
async fn a_signed_link_opens_one_file_for_anyone() {
    let (mut app, _) = as_new_user(library());
    let page = get(&app, "/view/pro/S/a.mp4").await.1;
    assert!(page.contains(r#"href="/share/pro/S/a.mp4""#), "{page}");
    assert!(page.contains(r#"href="/download/pro/S/a.mp4""#));
    let link = share(&app, "pro/S/a.mp4").await;
    assert!(link.starts_with("/file/pro/S/a.mp4?exp="), "{link}");
    let (status, _, _) = get(&app, "/share/pro/S/missing.mp4").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    app.identity = Some(Identity::Stranger);
    let (status, headers, body) = get_bytes(&app, &link).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, vec![0; 3]);
    assert_eq!(headers[header::CACHE_CONTROL], "private");
    assert_eq!(headers["x-robots-tag"], "noindex, nofollow, noarchive");
    let req = Request::head(&link)
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    assert_eq!(call(&app, req).await.status(), StatusCode::OK);
    // Range requests work, so a shared video seeks.
    let req = Request::get(&link)
        .header(header::HOST, "localhost")
        .header(header::RANGE, "bytes=1-")
        .body(Body::empty())
        .unwrap();
    assert_eq!(call(&app, req).await.status(), StatusCode::PARTIAL_CONTENT);

    // The same signature opens the file's thumbnail and preview too…
    let query = link.split_once('?').unwrap().1;
    for prefix in ["/thumb", "/preview"] {
        let (status, _, _) = get_bytes(&app, &format!("{prefix}/pro/S/a.mp4?{query}")).await;
        assert_ne!(status, StatusCode::SEE_OTHER, "{prefix}");
    }
    // …but nothing else.
    for uri in [
        format!("/file/pro/S/other.mp4?{query}"),
        format!("/download/pro/S/a.mp4?{query}"),
        format!("/view/pro/S/a.mp4?{query}"),
        format!("/cover/pro/S/a.mp4?{query}"),
        format!("/api/meta/pro/S/a.mp4?{query}"),
        format!("/pro/S?{query}"),
        "/file/pro/S/a.mp4".to_owned(),
    ] {
        let (status, _, _) = get_bytes(&app, &uri).await;
        assert!(
            matches!(status, StatusCode::SEE_OTHER | StatusCode::UNAUTHORIZED),
            "{uri}: {status}"
        );
    }
    // Writes never pass on a signed link.
    let req = Request::put(format!("/api/meta/pro/S/a.mp4?{query}"))
        .header(header::HOST, "localhost")
        .header(CSRF_HEADER, "1")
        .body(Body::empty())
        .unwrap();
    assert_eq!(call(&app, req).await.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_tampered_link_is_refused() {
    let (mut app, _) = as_new_user(library());
    let link = share(&app, "pro/S/a.mp4").await;
    app.identity = Some(Identity::Stranger);
    let exp = link
        .split(['?', '&'])
        .find(|p| p.starts_with("exp="))
        .unwrap();
    let sig_at = link.find("sig=").unwrap() + 4;
    let mut flipped = link.clone().into_bytes();
    flipped[sig_at] = if flipped[sig_at] == b'A' { b'B' } else { b'A' };
    for bad in [
        link.replace(exp, "exp=99999999999"),
        String::from_utf8(flipped).unwrap(),
        link.replace("a.mp4", "other.mp4"),
        format!("{link}&sig=AAAA"),
    ] {
        let (status, _, _) = get_bytes(&app, &bad).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{bad}");
    }
}

#[tokio::test]
async fn removing_the_user_ends_their_links() {
    let (mut app, id) = as_new_user(library());
    let link = share(&app, "pro/S/a.mp4").await;
    app.identity = Some(Identity::Stranger);
    assert_eq!(get_bytes(&app, &link).await.0, StatusCode::OK);
    app.state.auth.users().remove(&id).unwrap();
    assert_eq!(get_bytes(&app, &link).await.0, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_link_with_query_characters_in_the_path_works() {
    let (mut app, _) = as_new_user(open_to_guests(app(&[(
        "pro/S/a #1 & b?.mp4".to_owned(),
        3,
    )])));
    let link = share(&app, "pro/S/a #1 & b?.mp4").await;
    assert!(
        link.starts_with("/file/pro/S/a%20%231%20%26%20b%3F.mp4?exp="),
        "{link}"
    );
    app.identity = Some(Identity::Stranger);
    assert_eq!(get_bytes(&app, &link).await.0, StatusCode::OK);
}

#[tokio::test]
async fn the_share_page_is_not_cached() {
    let (app, _) = as_new_user(library());
    let (status, headers, _) = get_bytes(&app, "/share/pro/S/a.mp4").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(get(&app, "/static/share.js").await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_link_never_shows_more_than_its_user_can_see() {
    let (mut app, _) = as_new_user(library());
    let link = share(&app, "pro/S/a.mp4").await;
    let thumb = link.replacen("/file/", "/thumb/", 1);
    app.identity = Some(Identity::Stranger);
    assert_eq!(get_bytes(&app, &link).await.0, StatusCode::OK);
    // Hidden from users: the user who shared it can't see it now, so
    // neither can the link's holder.
    app.state
        .sections
        .set(crate::library::PRO, Visibility::Admins)
        .unwrap();
    for uri in [&link, &thumb] {
        let (status, _, _) = get_bytes(&app, uri).await;
        assert!(
            matches!(status, StatusCode::SEE_OTHER | StatusCode::NOT_FOUND),
            "{uri}: {status}"
        );
    }
    // Users can't share what they can't see either.
    app.identity = Some(Identity::User {
        id: app.state.auth.users().by_name("friend").unwrap().id,
        admin: false,
    });
    assert_eq!(
        get(&app, "/share/pro/S/a.mp4").await.0,
        StatusCode::NOT_FOUND
    );
    // Opening it to users again revives the link.
    app.state
        .sections
        .set(crate::library::PRO, Visibility::Users)
        .unwrap();
    app.identity = Some(Identity::Stranger);
    assert_eq!(get_bytes(&app, &link).await.0, StatusCode::OK);
}

#[tokio::test]
async fn guests_only_see_sections_open_to_guests() {
    let mut app = library();
    app.state
        .sections
        .set(crate::library::PRO, Visibility::Users)
        .unwrap();
    app.identity = None;
    let guest = guest_cookie(&app).await;
    for uri in [
        "/pro/S",
        "/view/pro/S/a.mp4",
        "/file/pro/S/a.mp4",
        "/download/pro/S/a.mp4",
    ] {
        let status = with_cookie(&app, Method::GET, uri, Some(&guest))
            .await
            .status();
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
    let status = with_cookie(&app, Method::GET, "/amateur/P", Some(&guest))
        .await
        .status();
    assert_eq!(status, StatusCode::OK);
}
