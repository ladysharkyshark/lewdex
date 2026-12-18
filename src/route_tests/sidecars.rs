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

    let (status, body, _) = get(&app, "/pro/S").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        cards(&body),
        [view("pro/S/clip.mp4"), view("pro/S/photo.jpg")]
    );

    // The folder card shows the cover image, through the folder's own path.
    let (_, body, _) = get(&app, "/pro").await;
    assert!(body.contains(r#"src="/thumb/pro/S""#), "{body}");
    let (status, _, ctype) = get_bytes_typed(&app, "/thumb/pro/S").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ctype.as_deref(), Some("image/jpeg"));

    for hidden in ["pro/S/clip.jpg", "pro/S/Cover.png"] {
        for route in ["/file", "/download", "/view", "/thumb"] {
            let (status, _, _) = get(&app, &views::url(route, hidden)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{route} {hidden}");
        }
    }
    // No preview of a folder.
    let (status, _, _) = get(&app, "/preview/pro/S").await;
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
    let (_, body, _) = get(&app, "/pro/S").await;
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
    let (_, body, _) = get(&app, "/pro").await;
    assert!(body.contains(r#"src="/thumb/pro/S/a.mp4""#), "{body}");
    let (status, _, _) = get(&app, "/thumb/pro/S").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

async fn get_bytes_typed(app: &TestApp, uri: &str) -> (StatusCode, Vec<u8>, Option<String>) {
    let (status, headers, body) = get_bytes(app, uri).await;
    let ctype = headers
        .get(header::CONTENT_TYPE)
        .map(|v| v.to_str().unwrap().to_owned());
    (status, body, ctype)
}
