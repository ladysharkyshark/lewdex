//! Likes, dislikes and the orgasm log over HTTP: who may do what, what
//! leaks, and that everything follows the video's content.

use super::*;
use crate::mediaid::MediaId;
use crate::sections::Visibility;
use vaultauth::{Identity, UserId};

fn user(n: u8) -> Identity {
    Identity::User {
        id: format!("{n:032x}").parse::<UserId>().unwrap(),
        admin: false,
    }
}

fn admin() -> Identity {
    Identity::User {
        id: format!("{:032x}", 0xadu8).parse::<UserId>().unwrap(),
        admin: true,
    }
}

async fn send(
    app: &TestApp,
    who: &Identity,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, String, axum::http::HeaderMap) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::ORIGIN, "http://localhost")
        .header("X-PornVault-Request", "1");
    if body.is_some() {
        req = req.header(header::CONTENT_TYPE, "application/json");
    }
    let mut req = req
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    req.extensions_mut()
        .insert(vaultauth::AssumeIdentity(who.clone()));
    let resp = call(app, req).await;
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap(), headers)
}

async fn rate(
    app: &TestApp,
    who: &Identity,
    path: &str,
    vote: &str,
) -> (StatusCode, serde_json::Value) {
    let (s, body, _) = send(
        app,
        who,
        "POST",
        "/api/rating",
        Some(serde_json::json!({ "path": path, "vote": vote })),
    )
    .await;
    (s, serde_json::from_str(&body).unwrap_or_default())
}

/// Three files in `pro`, which plain users may see.
fn videos() -> TestApp {
    let app = app(&[
        ("pro/S/a.mp4".to_owned(), 10),
        ("pro/S/b.mp4".to_owned(), 20),
        ("pro/S/photo.jpg".to_owned(), 30),
        ("amateur/P/hidden.mp4".to_owned(), 40),
    ]);
    app.state.sections.set("pro", Visibility::Users).unwrap();
    app
}

#[tokio::test]
async fn only_users_can_vote_and_totals_hide_below_the_minimum() {
    let app = videos(); // RATING_MIN_VOTES is 2 in tests
    // Strangers don't get past the login guard.
    let (s, _) = rate(&app, &Identity::Stranger, "pro/S/a.mp4", "like").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, r) = rate(&app, &user(1), "pro/S/a.mp4", "like").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(r["vote"], "like");
    assert!(r["likes"].is_null(), "one vote must not show a total: {r}");

    // An admin sees the raw count on the page; another user doesn't.
    let (_, page, _) = send(&app, &admin(), "GET", "/view/pro/S/a.mp4", None).await;
    assert!(
        page.contains(r#"<span class="count" data-likes>1</span>"#),
        "{page}"
    );
    let (_, page, _) = send(&app, &user(3), "GET", "/view/pro/S/a.mp4", None).await;
    assert!(page.contains("Ratings show after 2 votes"));
    assert!(
        page.contains(r#"<span class="count" data-likes></span>"#),
        "{page}"
    );
    assert!(page.contains(r#"data-vote="like" aria-pressed="false""#));

    let (_, r) = rate(&app, &user(2), "pro/S/a.mp4", "dislike").await;
    assert_eq!(
        (r["likes"].as_u64(), r["dislikes"].as_u64()),
        (Some(1), Some(1))
    );
    let (_, page, _) = send(&app, &user(3), "GET", "/view/pro/S/a.mp4", None).await;
    assert!(page.contains(r#"<span class="count" data-likes>1</span>"#));
    assert!(
        !page.contains(&format!("{:032x}", 1)),
        "a voter's ID leaked"
    );

    // Changing and taking back a vote.
    let (_, r) = rate(&app, &user(2), "pro/S/a.mp4", "none").await;
    assert_eq!(r["vote"], "none");
    assert!(r["likes"].is_null());
    let (s, _) = rate(&app, &user(1), "pro/S/a.mp4", "meh").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // Unknown paths can't be rated.
    for path in ["pro/S/missing.mp4", "pro/S/missing.jpg", "../etc/passwd"] {
        assert_eq!(
            rate(&app, &user(1), path, "like").await.0,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

#[tokio::test]
async fn votes_need_the_same_origin_header() {
    let app = videos();
    let mut req = Request::post("/api/rating")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"path":"pro/S/a.mp4","vote":"like"}"#))
        .unwrap();
    req.extensions_mut()
        .insert(vaultauth::AssumeIdentity(user(1)));
    assert_eq!(call(&app, req).await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn ratings_follow_the_video_through_a_move() {
    let app = videos();
    rate(&app, &user(1), "pro/S/a.mp4", "like").await;
    std::fs::create_dir_all(app.media.join("pro/T")).unwrap();
    std::fs::rename(
        app.media.join("pro/S/a.mp4"),
        app.media.join("pro/T/moved.mp4"),
    )
    .unwrap();
    app.state.lib.tasks().rescan.trigger().unwrap();
    let ids = Arc::clone(app.state.media_ids.store());
    eventually("the move", || ids.get("pro/T/moved.mp4").is_some()).await;

    let (_, liked, headers) = send(&app, &user(1), "GET", "/liked", None).await;
    assert!(liked.contains("/view/pro/T/moved.mp4"), "{liked}");
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    let (_, page, _) = send(&app, &user(1), "GET", "/view/pro/T/moved.mp4", None).await;
    assert!(
        page.contains(r#"data-vote="like" aria-pressed="true""#),
        "{page}"
    );
    // Someone else's list is their own.
    let (_, other, _) = send(&app, &user(2), "GET", "/liked", None).await;
    assert!(!other.contains("moved.mp4"));
    assert_eq!(
        send(&app, &Identity::Stranger, "GET", "/liked", None)
            .await
            .0,
        StatusCode::SEE_OTHER
    );
}

#[tokio::test]
async fn the_log_is_private_to_its_owner() {
    let app = videos();
    let came = |who: Identity, path: &'static str| {
        let app = &app;
        async move {
            send(
                app,
                &who,
                "POST",
                "/api/came",
                Some(serde_json::json!({ "path": path })),
            )
            .await
        }
    };
    let (s, body, _) = came(user(1), "pro/S/a.mp4").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body, r#"{"count":1}"#);
    let (_, body, _) = came(user(1), "pro/S/a.mp4").await;
    assert_eq!(body, r#"{"count":2}"#);
    came(user(1), "pro/S/b.mp4").await;
    assert_eq!(
        came(Identity::Stranger, "pro/S/a.mp4").await.0,
        StatusCode::UNAUTHORIZED
    );

    let (s, mine, headers) = send(&app, &user(1), "GET", "/me/log", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert!(
        mine.contains("/view/pro/S/a.mp4") && mine.contains("2×"),
        "{mine}"
    );
    assert_eq!(mine.matches("data-delete-id").count(), 3);
    // Not other users, not admins.
    for who in [user(2), admin()] {
        let (_, theirs, _) = send(&app, &who, "GET", "/me/log", None).await;
        assert!(theirs.contains("Nothing logged yet"), "{theirs}");
    }
    assert_eq!(
        send(&app, &Identity::Stranger, "GET", "/me/log", None)
            .await
            .0,
        StatusCode::SEE_OTHER
    );

    // Delete one entry, then everything.
    let id = mine
        .split(r#"data-delete-id=""#)
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let at = mine
        .split(r#"data-delete-at=""#)
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let del = serde_json::json!({ "id": id, "at": at });
    assert_eq!(
        send(
            &app,
            &user(2),
            "POST",
            "/api/came/delete",
            Some(del.clone())
        )
        .await
        .0,
        StatusCode::NOT_FOUND,
        "not theirs to delete"
    );
    assert_eq!(
        send(
            &app,
            &user(1),
            "POST",
            "/api/came/delete",
            Some(del.clone())
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        send(&app, &user(1), "POST", "/api/came/delete", Some(del))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let (_, mine, _) = send(&app, &user(1), "GET", "/me/log", None).await;
    assert_eq!(mine.matches("data-delete-id").count(), 2);
    assert_eq!(
        send(&app, &user(1), "POST", "/api/came/clear", None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let (_, mine, _) = send(&app, &user(1), "GET", "/me/log", None).await;
    assert!(mine.contains("Nothing logged yet"));
}

#[tokio::test]
async fn removing_an_account_removes_its_votes_and_log() {
    let app = videos();
    rate(&app, &user(1), "pro/S/a.mp4", "like").await;
    rate(&app, &user(2), "pro/S/a.mp4", "like").await;
    send(
        &app,
        &user(1),
        "POST",
        "/api/came",
        Some(serde_json::json!({ "path": "pro/S/a.mp4" })),
    )
    .await;
    let id = format!("{:032x}", 1).parse::<UserId>().unwrap();
    app.state.user_data.forget(&id);
    let a: MediaId = app.state.media_ids.store().get("pro/S/a.mp4").unwrap().1;
    let totals = app.state.user_data.ratings.totals(a, true).unwrap();
    assert_eq!(totals.likes, 1);
    let (_, mine, _) = send(&app, &user(1), "GET", "/me/log", None).await;
    assert!(mine.contains("Nothing logged yet"));
}

#[tokio::test]
async fn hidden_sections_stay_hidden_through_the_body_and_the_lists() {
    let app = videos(); // amateur is for admins only
    let hidden = "amateur/P/hidden.mp4";
    // The path comes in the body, past the guard's per-path check.
    assert_eq!(
        rate(&app, &user(1), hidden, "like").await.0,
        StatusCode::NOT_FOUND
    );
    let (s, _, _) = send(
        &app,
        &user(1),
        "POST",
        "/api/came",
        Some(serde_json::json!({ "path": hidden })),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(rate(&app, &admin(), hidden, "like").await.0, StatusCode::OK);

    // Liked while visible, then the section is hidden: the list keeps the
    // entry but says nothing about the file.
    rate(&app, &user(1), "pro/S/a.mp4", "like").await;
    send(
        &app,
        &user(1),
        "POST",
        "/api/came",
        Some(serde_json::json!({ "path": "pro/S/a.mp4" })),
    )
    .await;
    app.state.sections.set("pro", Visibility::Admins).unwrap();
    for page in ["/liked", "/me/log"] {
        let (s, body, _) = send(&app, &user(1), "GET", page, None).await;
        assert_eq!(s, StatusCode::OK, "{page}");
        assert!(
            !body.contains("pro/S/a.mp4") && body.contains("Not available"),
            "{page}: {body}"
        );
    }
}

// ------------------------------------------------------------------ photos (#64)

async fn came_at(app: &TestApp, who: &Identity, path: &str) -> (StatusCode, String) {
    let (s, body, _) = send(
        app,
        who,
        "POST",
        "/api/came",
        Some(serde_json::json!({ "path": path })),
    )
    .await;
    (s, body)
}

/// The part of `page` between `<section id="{id}"` and the next
/// `</section>`, or `None` if there is no such section.
fn section<'a>(page: &'a str, id: &str) -> Option<&'a str> {
    let start = page.find(&format!(r#"<section id="{id}""#))?;
    let rest = &page[start..];
    Some(&rest[..rest.find("</section>")?])
}

#[tokio::test]
async fn photos_can_be_liked_disliked_and_logged() {
    let app = videos();
    let (s, r) = rate(&app, &user(1), "pro/S/photo.jpg", "like").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(r["vote"], "like");
    assert!(r["likes"].is_null(), "one vote must not show a total: {r}");
    let (_, r) = rate(&app, &user(2), "pro/S/photo.jpg", "dislike").await;
    assert_eq!(
        (r["likes"].as_u64(), r["dislikes"].as_u64()),
        (Some(1), Some(1))
    );

    let (s, body) = came_at(&app, &user(1), "pro/S/photo.jpg").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body, r#"{"count":1}"#);
    let (_, body) = came_at(&app, &user(1), "pro/S/photo.jpg").await;
    assert_eq!(body, r#"{"count":2}"#);
    assert_eq!(
        came_at(&app, &Identity::Stranger, "pro/S/photo.jpg")
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );

    // The photo page has the bar, with the user's own vote pressed and the
    // tooltip naming a photo, not a video.
    let (_, page, _) = send(&app, &user(1), "GET", "/view/pro/S/photo.jpg", None).await;
    assert!(page.contains(r#"class="userbar""#), "{page}");
    assert!(
        page.contains(r#"data-vote="like" aria-pressed="true""#),
        "{page}"
    );
    assert!(page.contains(r#"<span class="count" data-likes>1</span>"#));
    assert!(
        page.contains("adds this photo to your private log"),
        "{page}"
    );
    assert!(!page.contains("adds this video"), "{page}");
}

#[tokio::test]
async fn video_pages_still_name_a_video() {
    let app = videos();
    let (_, page, _) = send(&app, &user(1), "GET", "/view/pro/S/a.mp4", None).await;
    assert!(
        page.contains("adds this video to your private log"),
        "{page}"
    );
}

#[tokio::test]
async fn liked_lists_videos_and_photos_separately() {
    let app = videos();
    let (_, empty, _) = send(&app, &user(1), "GET", "/liked", None).await;
    assert!(empty.contains("Nothing yet"), "{empty}");

    rate(&app, &user(1), "pro/S/a.mp4", "like").await;
    rate(&app, &user(1), "pro/S/photo.jpg", "like").await;
    rate(&app, &user(1), "pro/S/b.mp4", "dislike").await;
    let (s, liked, headers) = send(&app, &user(1), "GET", "/liked", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    let videos = section(&liked, "liked-videos").expect("a Videos section");
    let photos = section(&liked, "liked-photos").expect("a Photos section");
    assert!(videos.contains("<h2>Videos</h2>"), "{videos}");
    assert!(photos.contains("<h2>Photos</h2>"), "{photos}");
    assert!(videos.contains("/view/pro/S/a.mp4"), "{videos}");
    assert!(!videos.contains("photo.jpg"), "{videos}");
    assert!(photos.contains("/view/pro/S/photo.jpg"), "{photos}");
    assert!(!photos.contains(".mp4"), "{photos}");
    assert!(!liked.contains("b.mp4"), "a dislike is not a like: {liked}");

    // Only photos liked: no empty Videos heading.
    let (_, other, _) = {
        rate(&app, &user(2), "pro/S/photo.jpg", "like").await;
        send(&app, &user(2), "GET", "/liked", None).await
    };
    assert!(section(&other, "liked-videos").is_none(), "{other}");
    assert!(section(&other, "liked-photos").is_some(), "{other}");
}

#[tokio::test]
async fn the_log_lists_videos_and_photos_separately() {
    let app = videos();
    came_at(&app, &user(1), "pro/S/a.mp4").await;
    came_at(&app, &user(1), "pro/S/photo.jpg").await;
    came_at(&app, &user(1), "pro/S/photo.jpg").await;
    let (_, mine, headers) = send(&app, &user(1), "GET", "/me/log", None).await;
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    let videos = section(&mine, "log-videos").expect("a Videos section");
    let photos = section(&mine, "log-photos").expect("a Photos section");
    assert!(videos.contains("/view/pro/S/a.mp4") && videos.contains("1×"));
    assert!(!videos.contains("photo.jpg"), "{videos}");
    assert!(
        photos.contains("/view/pro/S/photo.jpg") && photos.contains("2×"),
        "{photos}"
    );
    assert!(!photos.contains(".mp4"), "{photos}");
    // The log itself keeps every entry, photos included, and each can go.
    assert_eq!(mine.matches("data-delete-id").count(), 3);
    // Nobody else sees it.
    for who in [user(2), admin()] {
        let (_, theirs, _) = send(&app, &who, "GET", "/me/log", None).await;
        assert!(theirs.contains("Nothing logged yet"), "{theirs}");
        assert!(!theirs.contains("photo.jpg"), "{theirs}");
    }
}

#[tokio::test]
async fn photo_ratings_and_log_follow_the_photo_through_a_move() {
    let app = videos();
    rate(&app, &user(1), "pro/S/photo.jpg", "like").await;
    came_at(&app, &user(1), "pro/S/photo.jpg").await;
    std::fs::create_dir_all(app.media.join("pro/T")).unwrap();
    std::fs::rename(
        app.media.join("pro/S/photo.jpg"),
        app.media.join("pro/T/moved.jpg"),
    )
    .unwrap();
    app.state.lib.tasks().rescan.trigger().unwrap();
    let ids = Arc::clone(app.state.media_ids.store());
    eventually("the move", || ids.get("pro/T/moved.jpg").is_some()).await;

    let (_, liked, _) = send(&app, &user(1), "GET", "/liked", None).await;
    let photos = section(&liked, "liked-photos").expect("a Photos section");
    assert!(photos.contains("/view/pro/T/moved.jpg"), "{liked}");
    let (_, mine, _) = send(&app, &user(1), "GET", "/me/log", None).await;
    let photos = section(&mine, "log-photos").expect("a Photos section");
    assert!(photos.contains("/view/pro/T/moved.jpg"), "{mine}");
    let (_, page, _) = send(&app, &user(1), "GET", "/view/pro/T/moved.jpg", None).await;
    assert!(
        page.contains(r#"data-vote="like" aria-pressed="true""#),
        "{page}"
    );
}

#[tokio::test]
async fn hidden_photos_and_sidecars_cannot_be_rated_or_logged() {
    let app = app(&[
        ("pro/S/a.mp4".to_owned(), 10),
        // a.mp4's same-name still: a sidecar, not a photo of its own.
        ("pro/S/a.jpg".to_owned(), 11),
        ("pro/S/cover.jpg".to_owned(), 12),
        ("pro/S/photo.jpg".to_owned(), 13),
        ("amateur/P/hidden.jpg".to_owned(), 14),
    ]);
    app.state.sections.set("pro", Visibility::Users).unwrap();
    for path in ["amateur/P/hidden.jpg", "pro/S/a.jpg", "pro/S/cover.jpg"] {
        assert_eq!(
            rate(&app, &user(1), path, "like").await.0,
            StatusCode::NOT_FOUND,
            "{path}"
        );
        assert_eq!(
            came_at(&app, &user(1), path).await.0,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    assert_eq!(
        rate(&app, &admin(), "amateur/P/hidden.jpg", "like").await.0,
        StatusCode::OK
    );

    // Liked while visible, then hidden: the entry stays, the file doesn't
    // show, and nothing says it was a photo.
    rate(&app, &user(1), "pro/S/photo.jpg", "like").await;
    came_at(&app, &user(1), "pro/S/photo.jpg").await;
    app.state.sections.set("pro", Visibility::Admins).unwrap();
    for page in ["/liked", "/me/log"] {
        let (_, body, _) = send(&app, &user(1), "GET", page, None).await;
        assert!(
            !body.contains("photo.jpg") && body.contains("Not available"),
            "{page}: {body}"
        );
        assert!(
            body.find(r#"<section id="liked-photos""#).is_none()
                && body.find(r#"<section id="log-photos""#).is_none(),
            "{page}: an unavailable entry must not reveal its kind: {body}"
        );
    }
}
