//! Guest passes and media gating through the real router (#43, #44): what a
//! guest reaches, that downloads need an account, and that a signed media
//! link opens exactly one file for anyone holding it.

use axum::http::Method;
use vaultauth::{Identity, Role, UserId};

use crate::sections::Visibility;

use super::*;
use vaultauth::fixtures::{admin, user};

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

/// Opens a fresh pass's link and returns the guest cookie it sets.
async fn guest_cookie(app: &TestApp) -> String {
    let issued = app
        .state
        .auth
        .passes()
        .issue("test", std::time::Duration::from_secs(3600))
        .unwrap();
    let pass = issued.link();
    let (id, secret) = pass
        .strip_prefix("/pass#")
        .unwrap()
        .split_once('.')
        .unwrap();
    let r = app
        .req(Method::POST, "/pass")
        .form(&format!("id={id}&secret={secret}"))
        .send()
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location.as_deref(), Some("/"));
    r.cookie(vaultauth::GUEST_COOKIE).expect("a guest cookie")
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
        let status = app.get(uri).cookie(&guest).send().await.status;
        assert_ne!(status, StatusCode::SEE_OTHER, "{uri}");
        assert_ne!(status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_ne!(status, StatusCode::FORBIDDEN, "{uri}");
    }
    let resp = app.get("/file/pro/S/a.mp4").cookie(&guest).send().await;
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(resp.headers[header::CACHE_CONTROL], "private");

    for (method, uri, want) in [
        (Method::GET, "/download/pro/S/a.mp4", StatusCode::FORBIDDEN),
        (Method::HEAD, "/download/pro/S/a.mp4", StatusCode::FORBIDDEN),
        (Method::GET, "/share/pro/S/a.mp4", StatusCode::NOT_FOUND),
        (Method::GET, "/admin/passes", StatusCode::NOT_FOUND),
        (Method::GET, "/admin/users", StatusCode::NOT_FOUND),
        (Method::GET, "/api/status", StatusCode::NOT_FOUND),
    ] {
        let status = app
            .req(method.clone(), uri)
            .cookie(&guest)
            .send()
            .await
            .status;
        assert_eq!(status, want, "{method} {uri}");
    }
    let r = app
        .req(Method::PUT, "/api/meta/pro/S/a.mp4")
        .cookie(&guest)
        .json(&serde_json::json!({ "metadata": {} }))
        .send()
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "no edits");
    let page = app
        .get("/view/pro/S/a.mp4")
        .cookie(&guest)
        .send()
        .await
        .body;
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
        let status = app.get(uri).cookie(&guest).send().await.status;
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
    let resp = app.get("/pass").send().await;
    assert_eq!(
        resp.status,
        StatusCode::OK,
        "the page, not a login redirect"
    );
    let resp = app.get("/pass.js").send().await;
    assert_eq!(resp.status, StatusCode::OK);
    let resp = app
        .req(Method::POST, "/pass")
        .form("id=nope&secret=nope")
        .send()
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    let resp = app.get("/robots.txt").send().await;
    assert_eq!(resp.status, StatusCode::OK);
    for uri in [
        "/file/pro/S/a.mp4",
        "/thumb/amateur/P/b.jpg",
        "/preview/pro/S/a.mp4",
        "/cover/pro/S/a.mp4",
        "/cover-preview/pro/S/a.mp4",
        "/download/pro/S/a.mp4",
        "/share/pro/S/a.mp4",
    ] {
        let resp = app.get(uri).send().await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER, "{uri}");
    }
}

#[tokio::test]
async fn users_and_admins_download() {
    for who in [admin(), user(1)] {
        let mut app = library();
        app.identity = Some(who.clone());
        let Resp {
            status, headers, ..
        } = app.get("/download/pro/S/a.mp4").send().await;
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
    let Resp {
        status, body: html, ..
    } = app.get(&views::url("/share", rel)).send().await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let start = html.find("href=\"/file/").expect("the link is shown") + 6;
    let end = start + html[start..].find('"').unwrap();
    html[start..end].replace("&amp;", "&")
}

#[tokio::test]
async fn a_signed_link_opens_one_file_for_anyone() {
    let (mut app, _) = as_new_user(library());
    let page = app.get("/view/pro/S/a.mp4").send().await.body;
    assert!(page.contains(r#"href="/share/pro/S/a.mp4""#), "{page}");
    assert!(page.contains(r#"href="/download/pro/S/a.mp4""#));
    let link = share(&app, "pro/S/a.mp4").await;
    assert!(link.starts_with("/file/pro/S/a.mp4?exp="), "{link}");
    let Resp { status, .. } = app.get("/share/pro/S/missing.mp4").send().await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    app.identity = Some(Identity::Stranger);
    let Resp {
        status,
        headers,
        bytes: body,
        ..
    } = app.get(&link).send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, vec![0; 3]);
    assert_eq!(headers[header::CACHE_CONTROL], "private");
    assert_eq!(headers["x-robots-tag"], "noindex, nofollow, noarchive");
    let r = app.req(Method::HEAD, &link).send().await;
    assert_eq!(r.status, StatusCode::OK);
    // Range requests work, so a shared video seeks.
    let r = app
        .get(&link)
        .header(header::RANGE, "bytes=1-")
        .send()
        .await;
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);

    // The same signature opens the file's thumbnail and preview too…
    let query = link.split_once('?').unwrap().1;
    for prefix in ["/thumb", "/preview"] {
        let Resp { status, .. } = app
            .get(&format!("{prefix}/pro/S/a.mp4?{query}"))
            .send()
            .await;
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
        let Resp { status, .. } = app.get(&uri).send().await;
        assert!(
            matches!(status, StatusCode::SEE_OTHER | StatusCode::UNAUTHORIZED),
            "{uri}: {status}"
        );
    }
    // Writes never pass on a signed link.
    let r = app
        .req(Method::PUT, &format!("/api/meta/pro/S/a.mp4?{query}"))
        .send()
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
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
        let Resp { status, .. } = app.get(&bad).send().await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{bad}");
    }
}

#[tokio::test]
async fn removing_the_user_ends_their_links() {
    let (mut app, id) = as_new_user(library());
    let link = share(&app, "pro/S/a.mp4").await;
    app.identity = Some(Identity::Stranger);
    assert_eq!(app.get(&link).send().await.status, StatusCode::OK);
    app.state.auth.users().remove(&id).unwrap();
    assert_eq!(app.get(&link).send().await.status, StatusCode::SEE_OTHER);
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
    assert_eq!(app.get(&link).send().await.status, StatusCode::OK);
}

#[tokio::test]
async fn the_share_page_is_not_cached() {
    let (app, _) = as_new_user(library());
    let Resp {
        status, headers, ..
    } = app.get("/share/pro/S/a.mp4").send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        app.get(&crate::http::assets::url("share.js"))
            .send()
            .await
            .status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_link_never_shows_more_than_its_user_can_see() {
    let (mut app, _) = as_new_user(library());
    let link = share(&app, "pro/S/a.mp4").await;
    let thumb = link.replacen("/file/", "/thumb/", 1);
    app.identity = Some(Identity::Stranger);
    assert_eq!(app.get(&link).send().await.status, StatusCode::OK);
    // Hidden from users: the user who shared it can't see it now, so
    // neither can the link's holder.
    app.state
        .sections
        .set(crate::library::PRO, Visibility::Admins)
        .unwrap();
    for uri in [&link, &thumb] {
        let Resp { status, .. } = app.get(uri).send().await;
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
        app.get("/share/pro/S/a.mp4").send().await.status,
        StatusCode::NOT_FOUND
    );
    // Opening it to users again revives the link.
    app.state
        .sections
        .set(crate::library::PRO, Visibility::Users)
        .unwrap();
    app.identity = Some(Identity::Stranger);
    assert_eq!(app.get(&link).send().await.status, StatusCode::OK);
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
        let status = app.get(uri).cookie(&guest).send().await.status;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
    let status = app.get("/amateur/P").cookie(&guest).send().await.status;
    assert_eq!(status, StatusCode::OK);
}
