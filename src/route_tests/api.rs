//! The metadata API beyond the happy path: cover uploads, staged covers,
//! stored covers and the error statuses.

use image::{AnimationDecoder as _, Delay, Frame, RgbaImage, codecs::gif::GifEncoder};

use super::*;
use crate::meta::{
    photo::testutil::{insert_after_ihdr, plain_jpeg, plain_png, png_chunk},
    records::MetaState,
};

fn animated_gif() -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut out);
        for shade in [0, 255] {
            let img = RgbaImage::from_pixel(4, 4, image::Rgba([shade, 0, 0, 255]));
            enc.encode_frame(Frame::from_parts(
                img,
                0,
                0,
                Delay::from_numer_denom_ms(100, 1),
            ))
            .unwrap();
        }
    }
    // Make sure the fixture really is animated.
    let frames = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(&out))
        .unwrap()
        .into_frames()
        .count();
    assert_eq!(frames, 2);
    out
}

fn apng() -> Vec<u8> {
    // An `acTL` chunk before the image data is what marks an APNG.
    insert_after_ihdr(
        &plain_png(4, 4),
        &[png_chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 0])],
    )
}

/// Waits until the metadata pass has read every file of the library.
async fn read_everything(app: &TestApp, files: usize) {
    let cache = Arc::clone(app.state.meta.cache());
    eventually("the startup scan", || cache.len() == files).await;
    let worker = Arc::clone(&app.state.metadata);
    tokio::task::spawn_blocking(move || worker.wait_idle())
        .await
        .unwrap();
}

#[tokio::test]
async fn cover_uploads_are_validated_transcoded_and_staged() {
    let mut app = app(&[]);
    app.state.policy = Policy { editing: true };

    let Resp {
        status,
        json: staged,
        ..
    } = app
        .req(Method::POST, "/api/cover-stage")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(plain_png(40, 30))
        .send()
        .await;
    assert_eq!(status, StatusCode::OK, "{staged}");
    let token = staged["token"].as_str().unwrap();
    assert_eq!(token.len(), 32);
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(staged["cover"]["mime"], "image/webp", "PNG is transcoded");
    assert_eq!(staged["cover"]["width"], 40);
    assert_eq!(staged["cover"]["animated"], false);
    assert_eq!(staged["preview_url"], format!("/api/cover-stage/{token}"));

    let Resp {
        status,
        headers,
        bytes: body,
        ..
    } = app
        .get(staged["preview_url"].as_str().unwrap())
        .send()
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "image/webp");
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
    assert!(headers.get(header::ETAG).is_none());
    assert!(body.starts_with(b"RIFF") && &body[8..12] == b"WEBP");

    let Resp {
        status,
        json: staged,
        ..
    } = app
        .req(Method::POST, "/api/cover-stage")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(plain_jpeg(16, 16))
        .send()
        .await;
    assert_eq!(status, StatusCode::OK, "{staged}");
    assert_eq!(staged["cover"]["mime"], "image/webp");

    let tiff = [b"II*\0".as_slice(), &[0; 60]].concat();
    for (what, bytes, message) in [
        (
            "junk",
            b"not an image at all".to_vec(),
            "not a recognised image",
        ),
        ("empty", Vec::new(), "not a recognised image"),
        ("animated GIF", animated_gif(), "animated GIF"),
        ("APNG", apng(), "animated PNG"),
        ("TIFF", tiff, "not supported"),
        (
            "broken PNG",
            plain_png(8, 8)[..40].to_vec(),
            "cannot decode",
        ),
    ] {
        let Resp {
            status, json: body, ..
        } = app
            .req(Method::POST, "/api/cover-stage")
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(bytes)
            .send()
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{what}: {body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains(message), "{what}: {error}");
        assert!(body["field"].is_null(), "{what}");
    }
}

#[tokio::test]
async fn staged_covers_are_only_reachable_by_a_well_formed_token() {
    let mut app = app(&[]);
    app.state.policy = Policy { editing: true };
    let Resp { json: staged, .. } = app
        .req(Method::POST, "/api/cover-stage")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(plain_png(8, 8))
        .send()
        .await;
    let token = staged["token"].as_str().unwrap().to_owned();
    // The file the token names exists; other spellings of a path must not reach it.
    let staged_dir = app.media.parent().unwrap().join("cache/staged");
    assert!(staged_dir.join(format!("{token}.img")).is_file());
    std::fs::write(staged_dir.join("secret.img"), b"secret").unwrap();

    for bad in [
        "secret".to_owned(),
        "..%2fstaged%2fsecret".to_owned(),
        format!("{token}0"),
        token[..31].to_owned(),
        format!("{}g", &token[..31]),
        "0123456789abcdef0123456789abcdef".to_owned(),
        format!("{token}.img"),
    ] {
        let Resp {
            status,
            bytes: body,
            ..
        } = app.get(&format!("/api/cover-stage/{bad}")).send().await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{bad}");
        assert_ne!(body, b"secret");
    }
}

#[tokio::test]
async fn meta_api_errors_have_their_statuses() {
    let files = [
        ("amateur/P/real.jpg".to_owned(), 0),
        ("pro/S/junk.mp4".to_owned(), 10),
        ("amateur/P/later.webp".to_owned(), 10),
    ];
    let mut app = app(&files);
    std::fs::write(app.media.join("amateur/P/real.jpg"), plain_jpeg(8, 8)).unwrap();
    app.state.lib.tasks().rescan.trigger().unwrap();
    let cache = Arc::clone(app.state.meta.cache());
    eventually("the photo to be read", || {
        cache
            .get("amateur/P/real.jpg")
            .is_some_and(|r| matches!(&r.state, MetaState::Ready(_)))
    })
    .await;
    read_everything(&app, 3).await;

    let status_of = async |uri: &str| {
        let r = app.req(Method::GET, uri).send().await;
        (r.status, r.json)
    };
    let (status, body) = status_of("/api/meta/pro/S/junk.mp4").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("cannot read file")
    );
    let (status, _) = status_of("/api/meta/amateur/P/later.webp").await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let (status, _) = status_of("/api/meta/amateur/P/missing.jpg").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = status_of("/api/meta/pro/../amateur/P/real.jpg").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, current) = status_of("/api/meta/amateur/P/real.jpg").await;
    assert_eq!(status, StatusCode::OK, "{current}");
    assert_eq!(current["editable"], false, "editing is off");
    // Photos have no cover.
    let Resp { status, .. } = app.get("/cover/amateur/P/real.jpg").send().await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let Resp { status, .. } = app.get("/cover/amateur/P/later.webp").send().await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    app.state.policy = Policy { editing: true };
    let put = async |body: serde_json::Value| {
        let r = app
            .req(Method::PUT, "/api/meta/amateur/P/real.jpg")
            .json(&body)
            .send()
            .await;
        (r.status, r.json)
    };
    let etag = current["etag"].clone();
    for (field, value, message) in [
        ("date", "2024-02-30", "YYYY"),
        ("date", "yesterday", "YYYY"),
        ("source", "javascript:alert(1)", "http"),
        ("source", "ftp://example.com/", "http"),
    ] {
        let (status, body) = put(serde_json::json!({
            "expected_etag": etag,
            "metadata": { field: value },
        }))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}={value}: {body}");
        assert_eq!(body["field"], field);
        assert!(body["error"].as_str().unwrap().contains(message), "{body}");
    }
    let (status, body) = put(serde_json::json!({
        "expected_etag": etag,
        "metadata": {},
        "cover": { "action": "set", "token": "0123456789abcdef0123456789abcdef" },
    }))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("expired"),
        "{body}"
    );
    let (status, body) = put(serde_json::json!({
        "expected_etag": "stale",
        "metadata": { "title": "New" },
    }))
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, _) = put(serde_json::json!({ "metadata": "not an object" })).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "axum's JSON rejection"
    );
    let (status, body) = put(serde_json::json!({
        "expected_etag": etag,
        "metadata": { "title": "New" },
    }))
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["snapshot"]["metadata"]["title"], "New");
    assert_ne!(body["etag"], etag);
    assert_eq!(body["editable"], true);
}

#[tokio::test]
async fn stored_covers_are_served_with_an_etag() {
    if !have_ffmpeg() {
        return;
    }
    let (mut app, _) = app_with_video().await;
    let cover = "/cover/pro/S/a.mkv";
    let Resp { status, .. } = app.get(cover).send().await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no cover yet");

    app.state.policy = Policy { editing: true };
    let Resp { json: staged, .. } = app
        .req(Method::POST, "/api/cover-stage")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(plain_png(30, 20))
        .send()
        .await;
    let Resp {
        bytes: staged_bytes,
        ..
    } = app
        .get(staged["preview_url"].as_str().unwrap())
        .send()
        .await;
    let set = serde_json::json!({ "action": "set", "token": staged["token"] });
    save_video(&app, |_| {}, "cover", set).await;

    let Resp {
        status,
        headers,
        bytes: body,
        ..
    } = app.get(cover).send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "image/webp");
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
    assert_eq!(body, staged_bytes);
    let etag = headers[header::ETAG].clone();
    let Resp {
        status,
        bytes: body,
        ..
    } = app
        .get(cover)
        .header(header::IF_NONE_MATCH, etag.clone())
        .send()
        .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());

    // An edit changes the file, so the tag changes with it.
    save_video(
        &app,
        |m| m["title"] = serde_json::json!("Retitled"),
        "cover",
        serde_json::json!({ "action": "keep" }),
    )
    .await;
    let Resp { status, .. } = app
        .get(cover)
        .header(header::IF_NONE_MATCH, etag.clone())
        .send()
        .await;
    assert_eq!(status, StatusCode::OK);

    save_video(
        &app,
        |_| {},
        "cover",
        serde_json::json!({ "action": "remove" }),
    )
    .await;
    let Resp { status, .. } = app.get(cover).send().await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
