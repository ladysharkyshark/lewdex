//! Deleting to the trash and out of it (#214), over HTTP: who may, what moves
//! on disk, and what happens to what users kept.

use super::*;
use crate::{mediaid::MediaId, sections::Visibility, trash::Trash, userdata::UserKey};
use vaultauth::fixtures::{admin, user};

/// `pro` (visible to users) with two videos, one with a still, and a trash
/// in its default place. Sizes differ, so content IDs do too.
fn library(extra: &[(&str, usize)]) -> TestApp {
    let mut files = vec![
        ("pro/S/a.mp4".to_owned(), 10),
        ("pro/S/a.jpg".to_owned(), 11),
        ("pro/S/b.mp4".to_owned(), 20),
    ];
    files.extend(extra.iter().map(|(r, n)| ((*r).to_owned(), *n)));
    let mut app = app(&files);
    app.state.sections.set("pro", Visibility::Users).unwrap();
    app.state.trash = Some(Arc::new(
        Trash::open(&app.media, &app.media.join(crate::trash::DEFAULT_DIR)).unwrap(),
    ));
    app
}

fn trash(app: &TestApp) -> &Trash {
    app.state.trash.as_deref().unwrap()
}

fn id_of(app: &TestApp, rel: &str) -> MediaId {
    app.state
        .media_ids
        .pass()
        .ensure(rel, &app.media.join(rel))
        .unwrap()
}

async fn post(app: &TestApp, who: &Identity, uri: &str, form: &str) -> Resp {
    app.req(Method::POST, uri).as_(who).form(form).send().await
}

async fn page(app: &TestApp, who: &Identity, uri: &str) -> String {
    let Resp { status, body, .. } = app.get(uri).as_(who).send().await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    body
}

/// What `user` keeps about the file `id`: their vote, whether it is in
/// their history, and how many log entries it has.
fn kept(app: &TestApp, who: &Identity, id: MediaId) -> (bool, bool, usize) {
    let key = UserKey::new(who.user_id().unwrap().as_str()).unwrap();
    let data = &app.state.user_data;
    (
        data.ratings.vote_of(&key, id).is_some(),
        data.history
            .entries(&key)
            .unwrap()
            .iter()
            .any(|w| w.id == id),
        data.log
            .entries(&key)
            .unwrap()
            .iter()
            .filter(|e| e.id == id)
            .count(),
    )
}

/// Likes, logs and half-watches `path` as `who`.
async fn use_it(app: &TestApp, who: &Identity, path: &str) {
    assert_eq!(rate(app, who, path, "like").await.0, StatusCode::OK);
    let came = app
        .req(Method::POST, "/api/came")
        .as_(who)
        .json(&serde_json::json!({ "path": path }))
        .send()
        .await;
    assert!(came.status.is_success(), "{}", came.body);
    let watched = app
        .req(Method::POST, "/api/watch")
        .as_(who)
        .json(&serde_json::json!({ "path": path, "position": 600.0, "duration": 1200.0 }))
        .send()
        .await;
    assert!(watched.status.is_success(), "{}", watched.body);
}

#[tokio::test]
async fn only_admins_delete_and_a_deletion_is_a_move() {
    let app = library(&[]);
    let me = user(1);
    let view = page(&app, &me, "/view/pro/S/a.mp4").await;
    assert!(
        !view.contains("/admin/delete"),
        "users get no delete button"
    );
    let view = page(&app, &admin(), "/view/pro/S/a.mp4").await;
    assert!(view.contains(r#"action="/admin/delete""#), "{view}");
    assert!(
        view.contains(r#"popovertarget="delete-dialog""#),
        "it asks first"
    );

    let r = post(&app, &me, "/admin/delete", "path=pro%2FS%2Fa.mp4").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(app.media.join("pro/S/a.mp4").is_file());

    let id = id_of(&app, "pro/S/a.mp4");
    let r = post(&app, &admin(), "/admin/delete", "path=pro%2FS%2Fa.mp4").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(r.location.as_deref(), Some("/pro/S"));
    // The video and its still went; the other video stayed.
    assert!(!app.media.join("pro/S/a.mp4").exists() && !app.media.join("pro/S/a.jpg").exists());
    assert!(app.media.join("pro/S/b.mp4").is_file());
    let items = trash(&app).list().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!((items[0].rel.as_str(), items[0].id), ("pro/S/a.mp4", id));
    assert_eq!(items[0].files, ["pro/S/a.jpg", "pro/S/a.mp4"]);

    // Gone from the library, and its URLs.
    eventually("the library to drop it", || {
        !app.state.media_ids.pass().store().contains_id(id)
    })
    .await;
    assert_eq!(
        app.get("/view/pro/S/a.mp4").send().await.status,
        StatusCode::NOT_FOUND
    );
    let folder = page(&app, &admin(), "/pro/S").await;
    assert!(
        !folder.contains("a.mp4") && folder.contains("b.mp4"),
        "{folder}"
    );
    // Something that isn't there can't be deleted.
    let r = post(&app, &admin(), "/admin/delete", "path=pro%2FS%2Fa.mp4").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = post(&app, &admin(), "/admin/delete", "path=..%2Fetc%2Fpasswd").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_trash_page_restores_and_deletes_for_good() {
    let app = library(&[]);
    let me = user(1);
    use_it(&app, &me, "pro/S/a.mp4").await;
    let id = id_of(&app, "pro/S/a.mp4");
    post(&app, &admin(), "/admin/delete", "path=pro%2FS%2Fa.mp4").await;
    let key = trash(&app).list().unwrap()[0].key.clone();

    // Only admins see the trash.
    assert_eq!(
        app.get("/admin/trash").as_(&me).send().await.status,
        StatusCode::NOT_FOUND
    );
    let listing = page(&app, &admin(), "/admin/trash").await;
    assert!(listing.contains("pro/S/a.mp4"), "{listing}");
    assert!(listing.contains(&format!(r#"value="{key}""#)));
    assert!(
        listing.contains(r#"popovertarget="empty-trash""#),
        "emptying asks first"
    );
    assert!(listing.contains("1 file (21 B)"), "{listing}");

    // While it is in the trash, the user's lists say it was deleted, and
    // nothing they kept is lost.
    eventually("the library to drop it", || {
        !app.state.media_ids.pass().store().contains_id(id)
    })
    .await;
    assert!(page(&app, &me, "/me/log").await.contains("Deleted"));
    assert!(page(&app, &me, "/liked").await.contains("Deleted"));
    assert_eq!(kept(&app, &me, id), (true, true, 1));

    // Restoring puts both files back, and the lists find it again.
    let r = post(&app, &me, "/admin/trash/restore", &format!("item={key}")).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "users can't restore");
    let r = post(
        &app,
        &admin(),
        "/admin/trash/restore",
        &format!("item={key}"),
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(app.media.join("pro/S/a.mp4").is_file() && app.media.join("pro/S/a.jpg").is_file());
    assert!(trash(&app).list().unwrap().is_empty());
    eventually("the library to find it again", || {
        app.state.media_ids.pass().store().contains_id(id)
    })
    .await;
    assert!(!page(&app, &me, "/me/log").await.contains("Deleted"));

    // Deleted for good: votes and history go, the log stays and says so.
    post(&app, &admin(), "/admin/delete", "path=pro%2FS%2Fa.mp4").await;
    let key = trash(&app).list().unwrap()[0].key.clone();
    let r = post(&app, &me, "/admin/trash/purge", &format!("item={key}")).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "users can't purge");
    eventually("the library to drop it", || {
        !app.state.media_ids.pass().store().contains_id(id)
    })
    .await;
    let r = post(&app, &admin(), "/admin/trash/purge", &format!("item={key}")).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(trash(&app).list().unwrap().is_empty());
    assert!(!app.media.join(".trash").join(&key).exists());
    assert_eq!(kept(&app, &me, id), (false, false, 1));
    assert!(page(&app, &me, "/me/log").await.contains("Deleted"));
    // Twice is not found.
    let r = post(&app, &admin(), "/admin/trash/purge", &format!("item={key}")).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn restoring_never_overwrites() {
    let app = library(&[]);
    post(&app, &admin(), "/admin/delete", "path=pro%2FS%2Fb.mp4").await;
    let key = trash(&app).list().unwrap()[0].key.clone();
    write(&app.media, "pro/S/b.mp4", 99);
    let r = post(
        &app,
        &admin(),
        "/admin/trash/restore",
        &format!("item={key}"),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert!(
        r.body.contains("Something else is where that file was"),
        "{}",
        r.body
    );
    assert_eq!(
        std::fs::metadata(app.media.join("pro/S/b.mp4"))
            .unwrap()
            .len(),
        99
    );
    assert_eq!(trash(&app).list().unwrap().len(), 1);
}

#[tokio::test]
async fn emptying_keeps_what_users_kept_of_a_copy_still_in_the_library() {
    // Same size, so the same (all-zero) content: a copy of a.mp4.
    let app = library(&[("pro/S/copy.mp4", 10)]);
    let me = user(1);
    use_it(&app, &me, "pro/S/a.mp4").await;
    use_it(&app, &me, "pro/S/b.mp4").await;
    let (a, b) = (id_of(&app, "pro/S/a.mp4"), id_of(&app, "pro/S/b.mp4"));
    assert_eq!(a, id_of(&app, "pro/S/copy.mp4"));
    post(&app, &admin(), "/admin/delete", "path=pro%2FS%2Fa.mp4").await;
    post(&app, &admin(), "/admin/delete", "path=pro%2FS%2Fb.mp4").await;
    assert_eq!(trash(&app).list().unwrap().len(), 2);
    eventually("the library to drop b", || {
        !app.state.media_ids.pass().store().contains_id(b)
    })
    .await;

    let r = post(&app, &admin(), "/admin/trash/empty", "").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(trash(&app).list().unwrap().is_empty());
    assert!(
        page(&app, &admin(), "/admin/trash")
            .await
            .contains("The trash is empty.")
    );
    assert_eq!(kept(&app, &me, a), (true, true, 1), "the copy keeps them");
    assert_eq!(kept(&app, &me, b), (false, false, 1));
}

#[tokio::test]
async fn nothing_is_deleted_while_editing_is_off() {
    let app = app(&[("pro/S/a.mp4".to_owned(), 10)]);
    assert!(app.state.trash.is_none(), "tests run with EDITING off");
    assert!(
        !app.media.join(crate::trash::DEFAULT_DIR).exists(),
        "no trash made"
    );
    assert!(
        !page(&app, &admin(), "/view/pro/S/a.mp4")
            .await
            .contains("/admin/delete")
    );
    assert!(
        page(&app, &admin(), "/admin/trash")
            .await
            .contains("Deleting is off")
    );
    // No such route: the browse route's 405.
    let r = post(&app, &admin(), "/admin/delete", "path=pro%2FS%2Fa.mp4").await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(app.media.join("pro/S/a.mp4").is_file());
}
