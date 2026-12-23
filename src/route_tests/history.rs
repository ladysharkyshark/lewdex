//! Watch history, resume and preferences (#52) over HTTP: what the player
//! reports, what the view page tells it, who sees the history, and the
//! account page's Preferences.

use axum::http::Method;
use vaultauth::fixtures::{guest, user};
use vaultauth::{Identity, UserId};

use super::*;
use crate::sections::Visibility;

fn videos() -> TestApp {
    let app = app(&[
        ("pro/S/long.mp4".to_owned(), 10),
        ("pro/S/short.mp4".to_owned(), 20),
        ("pro/S/photo.jpg".to_owned(), 30),
        ("amateur/P/hidden.mp4".to_owned(), 40),
    ]);
    app.state.sections.set("pro", Visibility::Users).unwrap();
    app
}

/// Reports `position` of `duration` seconds as the player does.
async fn report(
    app: &TestApp,
    who: &Identity,
    path: &str,
    position: f64,
    duration: f64,
) -> StatusCode {
    app.req(Method::POST, "/api/watch")
        .as_(who)
        .json(&serde_json::json!({ "path": path, "position": position, "duration": duration }))
        .send()
        .await
        .status
}

async fn page(app: &TestApp, who: &Identity, uri: &str) -> String {
    let Resp { status, body, .. } = app.get(uri).as_(who).send().await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    body
}

async fn set_prefs(app: &TestApp, who: &Identity, form: &str) -> StatusCode {
    app.req(Method::POST, "/account/preferences")
        .as_(who)
        .form(form)
        .send()
        .await
        .status
}

const LONG: f64 = 1200.0;

#[tokio::test]
async fn reports_make_a_private_history_and_a_resume_spot() {
    let app = videos();
    let me = user(1);
    // Before 5%: nothing.
    assert_eq!(
        report(&app, &me, "pro/S/long.mp4", 30.0, LONG).await,
        StatusCode::NO_CONTENT
    );
    assert!(
        page(&app, &me, "/me/history")
            .await
            .contains("Nothing watched yet")
    );
    let view = page(&app, &me, "/view/pro/S/long.mp4").await;
    assert!(view.contains("data-record"), "the player reports for users");
    assert!(!view.contains("data-resume"));

    // Halfway: listed, and the view page starts there.
    report(&app, &me, "pro/S/long.mp4", 600.0, LONG).await;
    let history = page(&app, &me, "/me/history").await;
    assert!(
        history.contains(r#"href="/view/pro/S/long.mp4""#),
        "{history}"
    );
    assert!(history.contains("stopped at 10:00"), "{history}");
    assert!(history.contains("Only you can see this page"));
    let view = page(&app, &me, "/view/pro/S/long.mp4").await;
    assert!(view.contains(r#"data-resume="600""#), "{view}");

    // Nobody else sees it, or gets the spot.
    let theirs = page(&app, &user(2), "/me/history").await;
    assert!(theirs.contains("Nothing watched yet"));
    assert!(
        !page(&app, &user(2), "/view/pro/S/long.mp4")
            .await
            .contains("data-resume")
    );

    // Past 90%: watched, and the spot is gone.
    report(&app, &me, "pro/S/long.mp4", 1100.0, LONG).await;
    let history = page(&app, &me, "/me/history").await;
    assert!(history.contains("· watched"), "{history}");
    assert!(!history.contains("stopped at"));
    assert!(
        !page(&app, &me, "/view/pro/S/long.mp4")
            .await
            .contains("data-resume")
    );
}

#[tokio::test]
async fn short_videos_are_listed_but_never_resumed() {
    let app = videos();
    let me = user(1);
    report(&app, &me, "pro/S/short.mp4", 120.0, 240.0).await;
    assert!(
        page(&app, &me, "/me/history")
            .await
            .contains("pro/S/short.mp4")
    );
    assert!(
        !page(&app, &me, "/view/pro/S/short.mp4")
            .await
            .contains("data-resume")
    );
}

#[tokio::test]
async fn only_users_report_and_only_videos_they_may_see() {
    let app = videos();
    assert_eq!(
        report(&app, &Identity::Stranger, "pro/S/long.mp4", 600.0, LONG).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        report(&app, &guest(), "pro/S/long.mp4", 600.0, LONG).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app.get("/me/history").as_(&guest()).send().await.status,
        StatusCode::NOT_FOUND
    );
    let view = app
        .get("/view/pro/S/long.mp4")
        .as_(&guest())
        .send()
        .await
        .body;
    assert!(
        !view.contains("data-record"),
        "guests' players report nothing"
    );
    let me = user(1);
    for path in [
        "amateur/P/hidden.mp4",
        "pro/S/photo.jpg",
        "pro/S/missing.mp4",
        "../etc/passwd",
    ] {
        assert_eq!(
            report(&app, &me, path, 600.0, LONG).await,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    for (position, duration) in [(-1.0, LONG), (1.0, f64::INFINITY)] {
        let status = app
            .req(Method::POST, "/api/watch")
            .as_(&me)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(format!(
                r#"{{"path":"pro/S/long.mp4","position":{position},"duration":{duration}}}"#
            ))
            .send()
            .await
            .status;
        assert_ne!(status, StatusCode::NO_CONTENT, "{position} of {duration}");
    }
    assert!(
        page(&app, &me, "/me/history")
            .await
            .contains("Nothing watched yet")
    );
}

#[tokio::test]
async fn preferences_turn_recording_and_resuming_off() {
    let app = videos();
    let me = user(1);
    report(&app, &me, "pro/S/long.mp4", 600.0, LONG).await;

    // Resume off: still recorded, but the video starts at the beginning.
    assert_eq!(
        set_prefs(&app, &me, "history=on").await,
        StatusCode::SEE_OTHER
    );
    let view = page(&app, &me, "/view/pro/S/long.mp4").await;
    assert!(
        view.contains("data-record") && !view.contains("data-resume"),
        "{view}"
    );

    // History off: nothing new is kept, what's there stays, and the
    // player stops reporting.
    assert_eq!(
        set_prefs(&app, &me, "resume=on").await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        report(&app, &me, "pro/S/short.mp4", 120.0, 240.0).await,
        StatusCode::NO_CONTENT
    );
    let history = page(&app, &me, "/me/history").await;
    assert!(history.contains("Your watch history is off"), "{history}");
    assert!(history.contains("pro/S/long.mp4"));
    assert!(!history.contains("pro/S/short.mp4"));
    let view = page(&app, &me, "/view/pro/S/long.mp4").await;
    assert!(
        !view.contains("data-record") && !view.contains("data-resume"),
        "{view}"
    );

    // Back on: resuming comes back too.
    set_prefs(&app, &me, "history=on&resume=on").await;
    assert!(
        page(&app, &me, "/view/pro/S/long.mp4")
            .await
            .contains("data-resume")
    );
    // Preferences are per user.
    assert!(
        page(&app, &user(2), "/view/pro/S/long.mp4")
            .await
            .contains("data-record")
    );
    assert_eq!(
        set_prefs(&app, &guest(), "history=on").await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn entries_can_be_deleted_and_the_history_cleared() {
    let app = videos();
    let me = user(1);
    report(&app, &me, "pro/S/long.mp4", 600.0, LONG).await;
    report(&app, &me, "pro/S/short.mp4", 120.0, 240.0).await;
    let history = page(&app, &me, "/me/history").await;
    let id = history
        .split(r#"data-unwatch-id=""#)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap()
        .to_owned();
    let delete = |who: Identity, id: String| {
        app.req(Method::POST, "/api/history/delete")
            .as_(&who)
            .json(&serde_json::json!({ "id": id }))
            .send()
    };
    // Someone else can't delete it (they have no such entry).
    assert_eq!(
        delete(user(2), id.clone()).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        delete(me.clone(), id.clone()).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(delete(me.clone(), id).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        app.req(Method::POST, "/api/history/clear")
            .as_(&me)
            .send()
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert!(
        page(&app, &me, "/me/history")
            .await
            .contains("Nothing watched yet")
    );
}

#[tokio::test]
async fn removing_an_account_removes_its_history_and_preferences() {
    let app = videos();
    let me = user(1);
    report(&app, &me, "pro/S/long.mp4", 600.0, LONG).await;
    set_prefs(&app, &me, "history=on").await;
    let id = format!("{:032x}", 1).parse::<UserId>().unwrap();
    app.state.user_data.forget(&id);
    assert!(
        page(&app, &me, "/me/history")
            .await
            .contains("Nothing watched yet")
    );
    let view = page(&app, &me, "/view/pro/S/long.mp4").await;
    assert!(view.contains("data-record"), "back to the defaults");
}

#[tokio::test]
async fn the_account_page_has_the_preferences() {
    let mut app = videos();
    app.identity = None;
    let peer = "127.0.0.1:5000";
    let token = app.state.auth.bootstrap_token().unwrap();
    let resp = super::access::browser(&app, Method::POST, &format!("/setup/{token}"), None, peer)
        .form("username=aya&password=correct+horse&confirm=correct+horse")
        .send()
        .await;
    let cookie = resp.cookie(vaultauth::COOKIE).expect("a session cookie");
    let account = |cookie: String| {
        super::access::browser(&app, Method::GET, "/account", Some(&cookie), peer).send()
    };
    let html = account(cookie.clone()).await.body;
    assert!(
        html.contains(r#"<h2 id="preferences">Preferences</h2>"#),
        "{html}"
    );
    assert!(html.contains(r#"name="history" checked"#), "{html}");
    assert!(html.contains(r#"name="resume" checked"#), "{html}");
    // The form posts back, and the page shows what was saved.
    let resp = super::access::browser(
        &app,
        Method::POST,
        "/account/preferences",
        Some(&cookie),
        peer,
    )
    .form("history=on")
    .send()
    .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let html = account(cookie).await.body;
    assert!(html.contains(r#"name="history" checked"#), "{html}");
    assert!(!html.contains(r#"name="resume" checked"#), "{html}");
}

#[tokio::test]
async fn started_and_watched_videos_are_marked_on_cards_for_their_viewer_only() {
    let app = videos();
    let me = user(1);
    // Whether the card of `rel` in `html` has the `mark` element.
    let has = |html: &str, rel: &str, mark: &str| {
        let card = html
            .split("<article")
            .find(|c| c.contains(&format!(r#"href="/view/{rel}""#)))
            .unwrap_or_else(|| panic!("no card for {rel}: {html}"));
        card.contains(mark)
    };
    let marked = |html: &str, rel: &str| has(html, rel, "watched-mark");
    let started = |html: &str, rel: &str| has(html, rel, "started-mark");
    let long = "pro/S/long.mp4";
    let short = "pro/S/short.mp4";

    // Before 5%: no mark. Partway: in progress, whatever the length.
    report(&app, &me, long, 30.0, LONG).await;
    assert!(!started(&page(&app, &me, "/pro/S").await, long));
    report(&app, &me, long, 600.0, LONG).await;
    report(&app, &me, short, 120.0, 240.0).await;
    let listing = page(&app, &me, "/pro/S").await;
    for rel in [long, short] {
        assert!(started(&listing, rel) && !marked(&listing, rel), "{rel}");
    }

    // Watched, and still so when started again.
    report(&app, &me, long, 1100.0, LONG).await;
    report(&app, &me, long, 600.0, LONG).await;
    app.req(Method::POST, "/api/rating")
        .as_(&me)
        .json(&serde_json::json!({ "path": long, "vote": "like" }))
        .send()
        .await;
    app.req(Method::POST, "/api/came")
        .as_(&me)
        .json(&serde_json::json!({ "path": long }))
        .send()
        .await;
    for uri in [
        "/",
        "/for-you/videos",
        "/for-you/videos?partial=1",
        "/pro/S",
        "/pro/S?partial=1",
        "/view/pro/S/short.mp4",
        "/liked",
        "/me/log",
    ] {
        assert!(marked(&page(&app, &me, uri).await, long), "{uri}");
    }
    let listing = page(&app, &me, "/pro/S").await;
    assert!(!marked(&listing, short) && !started(&listing, long));

    // Search has it once its index catches up with the file's content ID.
    let mut found = String::new();
    for _ in 0..200 {
        found = page(&app, &me, "/search?q=mp4").await;
        if found.contains("watched-mark") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(marked(&found, long) && !marked(&found, short), "{found}");

    // Nobody else sees it.
    for other in [user(2), guest()] {
        app.state.sections.set("pro", Visibility::Guests).unwrap();
        let listing = page(&app, &other, "/pro/S").await;
        assert!(!listing.contains("watched-mark") && !listing.contains("started-mark"));
    }

    // Clearing the history clears the marks.
    app.req(Method::POST, "/api/history/clear")
        .as_(&me)
        .send()
        .await;
    let listing = page(&app, &me, "/pro/S").await;
    assert!(!listing.contains("watched-mark") && !listing.contains("started-mark"));
}
