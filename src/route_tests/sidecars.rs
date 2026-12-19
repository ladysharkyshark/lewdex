//! Sidecar images: a folder's `cover.*` and a video's same-name still are
//! not library items, and nothing serves them as such.

use super::*;

/// A real 4x4 PNG, so a thumbnail can be made from it.
fn png(app: &TestApp, rel: &str) {
    let path = app.media.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    image::RgbImage::from_pixel(4, 4, image::Rgb([200, 30, 90]))
        .save(path)
        .unwrap();
}

#[tokio::test]
async fn sidecars_are_hidden_from_listings_search_and_file_routes() {
    let app = app(&[
        ("pro/S/clip.mp4".to_owned(), 10),
        ("pro/S/clip.jpg".to_owned(), 10),
        ("pro/S/photo.jpg".to_owned(), 10),
    ]);
    png(&app, "pro/S/Cover.png");
    app.state.lib.tasks().rescan.trigger().unwrap();
    eventually("the cover to be scanned", || {
        app.state.lib.folder_cover("pro/S").is_some()
    })
    .await;

    let Resp { status, body, .. } = app.get("/pro/S").send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        cards(&body),
        [view("pro/S/clip.mp4"), view("pro/S/photo.jpg")]
    );

    // The folder card shows the cover image, through the folder's own path.
    let Resp { body, .. } = app.get("/pro").send().await;
    assert!(body.contains(r#"src="/thumb/pro/S""#), "{body}");
    let Resp {
        status,
        content_type: ctype,
        ..
    } = app.get("/thumb/pro/S").send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ctype.as_deref(), Some("image/jpeg"));

    for hidden in ["pro/S/clip.jpg", "pro/S/Cover.png"] {
        for route in ["/file", "/download", "/view", "/thumb"] {
            let Resp { status, .. } = app.get(&views::url(route, hidden)).send().await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{route} {hidden}");
        }
    }
    // No preview of a folder.
    let Resp { status, .. } = app.get("/preview/pro/S").send().await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let mut found = Vec::new();
    for _ in 0..500 {
        found = search_for(&app, "clip").await;
        if !found.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(found, [view("pro/S/clip.mp4")]);
    assert!(search_for(&app, "cover").await.is_empty());
}

#[tokio::test]
async fn a_folder_cover_goes_once_it_is_deleted() {
    let app = app(&[("pro/S/a.mp4".to_owned(), 10)]);
    png(&app, "pro/S/cover.webp.png");
    png(&app, "pro/S/cover.jpg");
    app.state.lib.tasks().rescan.trigger().unwrap();
    eventually("the cover to be scanned", || {
        app.state.lib.folder_cover("pro/S").is_some()
    })
    .await;
    // `cover.webp.png` is not called cover: it stays a photo.
    let Resp { body, .. } = app.get("/pro/S").send().await;
    assert_eq!(
        cards(&body),
        [view("pro/S/a.mp4"), view("pro/S/cover.webp.png")]
    );

    std::fs::remove_file(app.media.join("pro/S/cover.jpg")).unwrap();
    app.state.lib.tasks().rescan.trigger().unwrap();
    eventually("the cover to go", || {
        app.state.lib.index().folder_cover("pro/S").is_none()
    })
    .await;
    let Resp { body, .. } = app.get("/pro").send().await;
    assert!(body.contains(r#"src="/thumb/pro/S/a.mp4""#), "{body}");
    let Resp { status, .. } = app.get("/thumb/pro/S").send().await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// The middle pixel of a JPEG response.
fn middle(jpeg: &[u8]) -> [u8; 3] {
    let img = image::load_from_memory(jpeg).unwrap().into_rgb8();
    img.get_pixel(img.width() / 2, img.height() / 2).0
}

fn near(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(y) < 12)
}

#[tokio::test]
async fn a_video_without_a_cover_uses_its_sidecar_still() {
    if !have_ffmpeg() {
        return;
    }
    let (mut app, _) = app_with_video().await;
    let Resp {
        status,
        bytes: frame,
        ..
    } = app.get("/thumb/pro/S/a.mkv").send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !near(middle(&frame), [200, 30, 90]),
        "a frame, not the sidecar"
    );
    let Resp { body: page, .. } = app.get(&view("pro/S/a.mkv")).send().await;
    assert!(!page.contains("cover-sidecar"));

    png(&app, "pro/S/a.png");
    app.state.lib.tasks().rescan.trigger().unwrap();
    eventually("the still to be scanned", || {
        app.state.lib.index().still_of("pro/S/a.mkv").is_some()
    })
    .await;
    let Resp {
        status,
        bytes: still,
        ..
    } = app.get("/thumb/pro/S/a.mkv").send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(near(middle(&still), [200, 30, 90]), "the sidecar");

    // The editor offers it as the cover, and staging it works like an upload.
    app.state.policy = Policy { editing: true };
    let Resp { body: page, .. } = app.get(&view("pro/S/a.mkv")).send().await;
    assert!(page.contains(r#"id="cover-sidecar""#), "{page}");
    let Resp {
        status,
        json: staged,
        ..
    } = app
        .api(Method::POST, "/api/cover-generate/sidecar/pro/S/a.mkv")
        .send()
        .await;
    assert_eq!(status, StatusCode::OK, "{staged}");
    assert_eq!(staged["cover"]["animated"], false);
    let Resp { status, .. } = app
        .api(
            Method::POST,
            "/api/cover-generate/sidecar/amateur/x/photo.jpg",
        )
        .send()
        .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Once saved, the embedded still comes first (here, the same picture;
    // the last still of the video itself may be served while it is made).
    let cover = serde_json::json!({ "action": "set", "token": staged["token"] });
    let saved = save_video(&app, |_| {}, "cover", cover).await;
    assert_eq!(saved["snapshot"]["cover"], staged["cover"]);
    let mut embedded = false;
    for _ in 0..250 {
        let Resp {
            status,
            bytes: still,
            ..
        } = app.get("/thumb/pro/S/a.mkv").send().await;
        assert_eq!(status, StatusCode::OK);
        if near(middle(&still), [200, 30, 90]) {
            embedded = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(embedded, "the embedded still is served");

    // Gone with the sidecar switched off for a video that has none.
    std::fs::remove_file(app.media.join("pro/S/a.png")).unwrap();
    app.state.lib.tasks().rescan.trigger().unwrap();
    eventually("the still to go", || {
        app.state.lib.index().still_of("pro/S/a.mkv").is_none()
    })
    .await;
    let Resp { status, .. } = app
        .api(Method::POST, "/api/cover-generate/sidecar/pro/S/a.mkv")
        .send()
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
