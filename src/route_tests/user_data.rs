//! Likes, dislikes and the orgasm log over HTTP: who may do what, what
//! leaks, and that everything follows the video's content.

use super::*;
use crate::mediaid::MediaId;
use crate::sections::Visibility;
use vaultauth::fixtures::{admin, user};
use vaultauth::{Identity, UserId};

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
    let Resp { body: page, .. } = app.get("/view/pro/S/a.mp4").as_(&admin()).send().await;
    assert!(
        page.contains(r#"<span class="count" data-likes>1</span>"#),
        "{page}"
    );
    let Resp { body: page, .. } = app.get("/view/pro/S/a.mp4").as_(&user(3)).send().await;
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
    let Resp { body: page, .. } = app.get("/view/pro/S/a.mp4").as_(&user(3)).send().await;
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
async fn cross_site_votes_are_refused() {
    let app = videos();
    let r = app
        .req(Method::POST, "/api/rating")
        .as_(&user(1))
        .header("sec-fetch-site", "cross-site")
        .json(&serde_json::json!({ "path": "pro/S/a.mp4", "vote": "like" }))
        .send()
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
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
    let ids = Arc::clone(app.state.media_ids.pass().store());
    eventually("the move", || ids.get("pro/T/moved.mp4").is_some()).await;

    let Resp {
        body: liked,
        headers,
        ..
    } = app.get("/liked").as_(&user(1)).send().await;
    assert!(liked.contains("/view/pro/T/moved.mp4"), "{liked}");
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    let Resp { body: page, .. } = app.get("/view/pro/T/moved.mp4").as_(&user(1)).send().await;
    assert!(
        page.contains(r#"data-vote="like" aria-pressed="true""#),
        "{page}"
    );
    // Someone else's list is their own.
    let Resp { body: other, .. } = app.get("/liked").as_(&user(2)).send().await;
    assert!(!other.contains("moved.mp4"));
    assert_eq!(
        app.get("/liked")
            .as_(&Identity::Stranger)
            .send()
            .await
            .status,
        StatusCode::SEE_OTHER
    );
}

#[tokio::test]
async fn the_log_is_private_to_its_owner() {
    let app = videos();
    let came = |who: Identity, path: &'static str| {
        let app = &app;
        async move {
            app.req(Method::POST, "/api/came")
                .as_(&who)
                .json(&serde_json::json!({ "path": path }))
                .send()
                .await
        }
    };
    let Resp {
        status: s, body, ..
    } = came(user(1), "pro/S/a.mp4").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body, r#"{"count":1}"#);
    let Resp { body, .. } = came(user(1), "pro/S/a.mp4").await;
    assert_eq!(body, r#"{"count":2}"#);
    came(user(1), "pro/S/b.mp4").await;
    assert_eq!(
        came(Identity::Stranger, "pro/S/a.mp4").await.status,
        StatusCode::UNAUTHORIZED
    );

    let Resp {
        status: s,
        body: mine,
        headers,
        ..
    } = app.get("/me/log").as_(&user(1)).send().await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert!(
        mine.contains("/view/pro/S/a.mp4") && mine.contains("2×"),
        "{mine}"
    );
    assert_eq!(mine.matches("data-delete-id").count(), 3);
    // Not other users, not admins.
    for who in [user(2), admin()] {
        let Resp { body: theirs, .. } = app.get("/me/log").as_(&who).send().await;
        assert!(theirs.contains("Nothing logged yet"), "{theirs}");
    }
    assert_eq!(
        app.get("/me/log")
            .as_(&Identity::Stranger)
            .send()
            .await
            .status,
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
        app.req(Method::POST, "/api/came/delete")
            .as_(&user(2))
            .json(&del.clone())
            .send()
            .await
            .status,
        StatusCode::NOT_FOUND,
        "not theirs to delete"
    );
    assert_eq!(
        app.req(Method::POST, "/api/came/delete")
            .as_(&user(1))
            .json(&del.clone())
            .send()
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.req(Method::POST, "/api/came/delete")
            .as_(&user(1))
            .json(&del)
            .send()
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let Resp { body: mine, .. } = app.get("/me/log").as_(&user(1)).send().await;
    assert_eq!(mine.matches("data-delete-id").count(), 2);
    assert_eq!(
        app.req(Method::POST, "/api/came/clear")
            .as_(&user(1))
            .send()
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    let Resp { body: mine, .. } = app.get("/me/log").as_(&user(1)).send().await;
    assert!(mine.contains("Nothing logged yet"));
}

#[tokio::test]
async fn removing_an_account_removes_its_votes_and_log() {
    let app = videos();
    rate(&app, &user(1), "pro/S/a.mp4", "like").await;
    rate(&app, &user(2), "pro/S/a.mp4", "like").await;
    app.req(Method::POST, "/api/came")
        .as_(&user(1))
        .json(&serde_json::json!({ "path": "pro/S/a.mp4" }))
        .send()
        .await;
    let id = format!("{:032x}", 1).parse::<UserId>().unwrap();
    app.state.user_data.forget(&id);
    let a: MediaId = app
        .state
        .media_ids
        .pass()
        .store()
        .get("pro/S/a.mp4")
        .unwrap()
        .1;
    let totals = app.state.user_data.ratings.totals(a, true).unwrap();
    assert_eq!(totals.likes, 1);
    let Resp { body: mine, .. } = app.get("/me/log").as_(&user(1)).send().await;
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
    let Resp { status: s, .. } = app
        .req(Method::POST, "/api/came")
        .as_(&user(1))
        .json(&serde_json::json!({ "path": hidden }))
        .send()
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(rate(&app, &admin(), hidden, "like").await.0, StatusCode::OK);

    // Liked while visible, then the section is hidden: the list keeps the
    // entry but says nothing about the file.
    rate(&app, &user(1), "pro/S/a.mp4", "like").await;
    app.req(Method::POST, "/api/came")
        .as_(&user(1))
        .json(&serde_json::json!({ "path": "pro/S/a.mp4" }))
        .send()
        .await;
    app.state.sections.set("pro", Visibility::Admins).unwrap();
    for page in ["/liked", "/me/log"] {
        let Resp {
            status: s, body, ..
        } = app.get(page).as_(&user(1)).send().await;
        assert_eq!(s, StatusCode::OK, "{page}");
        assert!(
            !body.contains("pro/S/a.mp4") && body.contains("Not available"),
            "{page}: {body}"
        );
    }
}

// ------------------------------------------------------------------ photos (#64)

async fn came_at(app: &TestApp, who: &Identity, path: &str) -> (StatusCode, String) {
    let Resp {
        status: s, body, ..
    } = app
        .req(Method::POST, "/api/came")
        .as_(who)
        .json(&serde_json::json!({ "path": path }))
        .send()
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
    let Resp { body: page, .. } = app.get("/view/pro/S/photo.jpg").as_(&user(1)).send().await;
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
    let Resp { body: page, .. } = app.get("/view/pro/S/a.mp4").as_(&user(1)).send().await;
    assert!(
        page.contains("adds this video to your private log"),
        "{page}"
    );
}

#[tokio::test]
async fn liked_lists_videos_and_photos_separately() {
    let app = videos();
    let Resp { body: empty, .. } = app.get("/liked").as_(&user(1)).send().await;
    assert!(empty.contains("Nothing yet"), "{empty}");

    rate(&app, &user(1), "pro/S/a.mp4", "like").await;
    rate(&app, &user(1), "pro/S/photo.jpg", "like").await;
    rate(&app, &user(1), "pro/S/b.mp4", "dislike").await;
    let Resp {
        status: s,
        body: liked,
        headers,
        ..
    } = app.get("/liked").as_(&user(1)).send().await;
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
    let Resp { body: other, .. } = {
        rate(&app, &user(2), "pro/S/photo.jpg", "like").await;
        app.get("/liked").as_(&user(2)).send().await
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
    let Resp {
        body: mine,
        headers,
        ..
    } = app.get("/me/log").as_(&user(1)).send().await;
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
        let Resp { body: theirs, .. } = app.get("/me/log").as_(&who).send().await;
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
    let ids = Arc::clone(app.state.media_ids.pass().store());
    eventually("the move", || ids.get("pro/T/moved.jpg").is_some()).await;

    let Resp { body: liked, .. } = app.get("/liked").as_(&user(1)).send().await;
    let photos = section(&liked, "liked-photos").expect("a Photos section");
    assert!(photos.contains("/view/pro/T/moved.jpg"), "{liked}");
    let Resp { body: mine, .. } = app.get("/me/log").as_(&user(1)).send().await;
    let photos = section(&mine, "log-photos").expect("a Photos section");
    assert!(photos.contains("/view/pro/T/moved.jpg"), "{mine}");
    let Resp { body: page, .. } = app.get("/view/pro/T/moved.jpg").as_(&user(1)).send().await;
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
        let Resp { body, .. } = app.get(page).as_(&user(1)).send().await;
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

#[tokio::test]
async fn a_shared_log_shows_titles_and_times_to_anyone_with_the_link() {
    let app = videos();
    let users = app.state.auth.users();
    users.create_first_admin("admin", "unused".into()).unwrap();
    let (id, _) = users
        .create(
            "friend",
            vaultauth::Role::User,
            std::time::Duration::from_secs(3600),
        )
        .unwrap();
    let friend = Identity::User {
        id: id.clone(),
        admin: false,
    };
    app.req(Method::POST, "/api/came")
        .as_(&friend)
        .json(&serde_json::json!({ "path": "pro/S/a.mp4" }))
        .send()
        .await;
    let Resp { body: mine, .. } = app.get("/me/log").as_(&friend).send().await;
    assert!(mine.contains(r#"href="/me/log/share""#), "{mine}");
    let Resp {
        status,
        headers,
        body: page,
        ..
    } = app.get("/me/log/share").as_(&friend).send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    let start = page
        .find(r#"href="/log/shared?"#)
        .expect("the link is shown")
        + 6;
    let link = page[start..start + page[start..].find('"').unwrap()].replace("&amp;", "&");

    let open = |uri: String| {
        let app = &app;
        async move { app.get(&uri).as_(&Identity::Stranger).send().await }
    };
    let Resp {
        status,
        headers,
        body: shared,
        ..
    } = open(link.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(shared.contains("friend\u{2019}s log"), "{shared}");
    assert!(
        shared.contains(">a.mp4<") && shared.contains("<time"),
        "{shared}"
    );
    for leak in [
        "/view/",
        "/file/",
        "/thumb/",
        "data-delete-id",
        "data-clear-log",
    ] {
        assert!(!shared.contains(leak), "{leak}: {shared}");
    }
    // Signed-in visitors see the same page.
    assert_eq!(open(link.clone()).await.status, StatusCode::OK);
    assert!(
        app.get(&link)
            .as_(&user(2))
            .send()
            .await
            .body
            .contains(">a.mp4<")
    );

    // Anything but the genuine link is a 404.
    let query = link.split_once('?').unwrap().1;
    let file_link = format!(
        "/log/shared?{}",
        app.state.auth.media_links().mint("pro/S/a.mp4", &id).query
    );
    let admin_id = users.by_name("admin").unwrap().id;
    for bad in [
        "/log/shared".to_owned(),
        format!(
            "/log/shared?{}",
            query.replace(id.as_str(), admin_id.as_str())
        ),
        format!("{link}&sig=AAAA"),
        file_link,
    ] {
        assert_eq!(
            open(bad.clone()).await.status,
            StatusCode::NOT_FOUND,
            "{bad}"
        );
    }

    // Titles follow what the owner may see now.
    app.state.sections.set("pro", Visibility::Admins).unwrap();
    let shared = open(link.clone()).await.body;
    assert!(
        shared.contains("Not available") && !shared.contains("a.mp4"),
        "{shared}"
    );

    // "Revoke my shared links" ends it.
    users.revoke_links(&id).unwrap();
    assert_eq!(open(link).await.status, StatusCode::NOT_FOUND);
}
