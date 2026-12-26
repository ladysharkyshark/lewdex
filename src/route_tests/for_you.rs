//! For you (#66) over HTTP: the home sections, the per-kind pages and
//! their paging, and what each viewer gets.

use super::*;
use std::time::SystemTime;

use crate::{library::Kind, sections::Visibility};
use vaultauth::fixtures::user;

/// The card links inside `<section id="for-you-{kind}">`.
fn section_cards(html: &str, kind: &str) -> Vec<String> {
    let open = format!(r#"id="for-you-{kind}""#);
    let Some(start) = html.find(&open) else {
        return Vec::new();
    };
    let rest = &html[start..];
    let end = rest.find("</section>").unwrap();
    cards(&rest[..end])
}

/// Videos in two studios and photos; every size differs, so no two files
/// share a content ID.
fn library() -> TestApp {
    let mut files = Vec::new();
    for (i, rel) in [
        "pro/S1/a.mp4",
        "pro/S1/b.mp4",
        "pro/S1/c.mp4",
        "pro/S2/x.mp4",
        "pro/S2/y.mp4",
        "pro/S2/z.mp4",
        "pro/S1/p.jpg",
        "pro/S2/q.jpg",
        "amateur/P/hidden.mp4",
    ]
    .into_iter()
    .enumerate()
    {
        files.push((rel.to_owned(), i + 1));
    }
    let app = app(&files);
    app.state.sections.set("pro", Visibility::Users).unwrap();
    app
}

/// Waits until the recommender holds `n` videos and every file has its
/// content ID: a new ID rebuilds the lists, which would restart a scroll.
pub(super) async fn loaded(app: &TestApp, n: usize) {
    eventually("every file to have a content ID", || {
        app.state.media_ids.pass().store().len() == app.state.lib.files().len()
    })
    .await;
    eventually("the recommender to see the library", || {
        app.state
            .recommend
            .for_you(None, Kind::Video, None, SystemTime::now())
            .files
            .len()
            == n
    })
    .await;
}

#[tokio::test]
async fn home_has_a_videos_and_a_photos_section() {
    let app = library();
    loaded(&app, 7).await;
    let Resp {
        status, body: html, ..
    } = app.get("/").as_(&user(1)).send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("<h1>For you</h1>"), "{html}");
    let videos = section_cards(&html, "video");
    let mut photos = section_cards(&html, "photo");
    photos.sort();
    assert_eq!(videos.len(), 6, "{html}");
    assert!(videos.iter().all(|c| c.ends_with(".mp4")));
    assert_eq!(photos, [view("pro/S1/p.jpg"), view("pro/S2/q.jpg")]);
    assert!(
        !html.contains("hidden.mp4"),
        "a section the user can't see never shows"
    );
    assert!(
        html.contains("The newest additions"),
        "no signals yet: {html}"
    );
    assert!(!html.contains("/for-you/videos"), "nothing more to show");
    // The old section tiles are gone; the menu bar links the sections.
    assert!(!html.contains("items · "));
}

#[tokio::test]
async fn your_votes_shape_your_list_and_nobody_else_s() {
    let app = library();
    loaded(&app, 7).await;
    let Resp { body: before, .. } = app.get("/").as_(&user(1)).send().await;
    assert_eq!(
        rate(&app, &user(1), "pro/S2/x.mp4", "like").await.0,
        StatusCode::OK
    );
    assert_eq!(
        rate(&app, &user(1), "pro/S1/a.mp4", "dislike").await.0,
        StatusCode::OK
    );
    let Resp { body: html, .. } = app.get("/").as_(&user(1)).send().await;
    let videos = section_cards(&html, "video");
    assert!(html.contains("Picked for you"), "{html}");
    let mut top = videos[..2].to_vec();
    top.sort();
    assert_eq!(
        top,
        [view("pro/S2/y.mp4"), view("pro/S2/z.mp4")],
        "the liked file's studio first: {videos:?}"
    );
    assert_eq!(
        videos[2],
        view("pro/S2/x.mp4"),
        "the liked file itself, pushed down"
    );
    assert!(!videos.contains(&view("pro/S1/a.mp4")), "disliked: gone");
    assert_eq!(
        section_cards(&html, "photo"),
        section_cards(&before, "photo"),
        "video votes leave the photos alone"
    );
    // Another user still sees the newest.
    let Resp { body: other, .. } = app.get("/").as_(&user(2)).send().await;
    assert_eq!(
        section_cards(&other, "video"),
        section_cards(&before, "video")
    );
}

#[tokio::test]
async fn a_kind_s_page_scrolls_through_its_whole_list() {
    let files: Vec<(String, usize)> = (1..=30)
        .map(|i| (format!("pro/S/v{i:02}.mp4"), i))
        .chain([("pro/S/p.jpg".to_owned(), 100)])
        .collect();
    let app = app(&files);
    loaded(&app, 30).await;
    let Resp { body: home, .. } = app.get("/").send().await;
    assert_eq!(section_cards(&home, "video").len(), 24);
    assert!(home.contains(r#"href="/for-you/videos""#), "{home}");
    assert!(!home.contains(r#"href="/for-you/photos""#));

    let Resp {
        status, body: page, ..
    } = app.get("/for-you/videos").send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&format!(
        r#"src="{}""#,
        crate::http::assets::url("foryou.js")
    )));
    let first = cards(&page);
    assert_eq!(first.len(), 24);
    let more = next_page(&page).expect("a Load more link");
    let Resp { body: rest, .. } = app.get(&format!("{more}&partial=1")).send().await;
    let rest_cards = cards(&rest);
    assert_eq!(rest_cards.len(), 6);
    assert!(next_page(&rest).is_none(), "the end: {rest}");
    let mut all: Vec<String> = first.into_iter().chain(rest_cards).collect();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), 30, "every video exactly once");

    // A cursor from a list that has since been rebuilt starts over rather
    // than repeating or skipping cards.
    let stale = "/for-you/videos?after=999999.24";
    let Resp { body: frag, .. } = app.get(&format!("{stale}&partial=1")).send().await;
    assert!(cards(&frag).is_empty());
    assert!(frag.contains("Start again from the top"), "{frag}");
    let Resp { body: page, .. } = app.get(stale).send().await;
    assert_eq!(cards(&page).len(), 24);
    assert!(page.contains("starts again from the top"), "{page}");

    let Resp { body: photos, .. } = app.get("/for-you/photos").send().await;
    assert_eq!(cards(&photos), [view("pro/S/p.jpg")]);
    assert!(next_page(&photos).is_none());
}

#[tokio::test]
async fn nobody_with_no_open_section_sees_files() {
    let app = library();
    app.state.sections.set("pro", Visibility::Admins).unwrap();
    app.state
        .sections
        .set("amateur", Visibility::Admins)
        .unwrap();
    loaded(&app, 7).await;
    let Resp { body: html, .. } = app.get("/").as_(&user(1)).send().await;
    assert!(html.contains("Nothing here is open to you yet."), "{html}");
    assert!(cards(&html).is_empty());
    let Resp { body: page, .. } = app.get("/for-you/videos").as_(&user(1)).send().await;
    assert!(cards(&page).is_empty());
}
