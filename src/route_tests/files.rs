//! Serving files: `/file` and `/download` (ranges, revalidation, the
//! download name), the home page and the static assets.

use axum::http::HeaderValue;
use percent_encoding::percent_decode_str;

use super::*;
use crate::attachment;

/// 100 distinct bytes, so a range is recognisable.
fn numbered() -> Vec<u8> {
    (0..100).collect()
}

/// A GET with extra headers.
async fn get_with(
    app: &TestApp,
    uri: &str,
    headers: &[(header::HeaderName, &str)],
) -> (StatusCode, header::HeaderMap, Vec<u8>) {
    let mut req = Request::get(uri).header(header::HOST, "localhost");
    for (k, v) in headers {
        req = req.header(k, *v);
    }
    let resp = call(app, req.body(Body::empty()).unwrap()).await;
    let (parts, body) = resp.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (parts.status, parts.headers, body.to_vec())
}

#[tokio::test]
async fn files_are_served_with_ranges_and_revalidation() {
    let app = app(&[
        ("pro/S/a.mp4".to_owned(), 100),
        ("amateur/P/b.jpg".to_owned(), 3),
    ]);
    std::fs::write(app.media.join("pro/S/a.mp4"), numbered()).unwrap();
    let uri = "/file/pro/S/a.mp4";

    let (status, headers, body) = get_with(&app, uri, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, numbered());
    assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
    assert!(
        headers.get(header::CONTENT_DISPOSITION).is_none(),
        "plays inline"
    );
    let etag = headers[header::ETAG].to_str().unwrap().to_owned();
    let modified = headers[header::LAST_MODIFIED].to_str().unwrap().to_owned();

    // Seeking.
    let (status, headers, body) = get_with(&app, uri, &[(header::RANGE, "bytes=10-19")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers[header::CONTENT_RANGE], "bytes 10-19/100");
    assert_eq!(body, numbered()[10..20]);
    let (status, _, body) = get_with(&app, uri, &[(header::RANGE, "bytes=-5")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, numbered()[95..]);
    let (status, headers, _) = get_with(&app, uri, &[(header::RANGE, "bytes=200-")]).await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(headers[header::CONTENT_RANGE], "bytes */100");

    // A browser holding the file is told so.
    let (status, _, body) = get_with(&app, uri, &[(header::IF_NONE_MATCH, &etag)]).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    let (status, _, _) = get_with(&app, uri, &[(header::IF_MODIFIED_SINCE, &modified)]).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    let (status, _, _) = get_with(&app, uri, &[(header::IF_NONE_MATCH, "\"other\"")]).await;
    assert_eq!(status, StatusCode::OK);

    // HEAD answers without a body.
    let req = Request::head(uri)
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    let resp = call(&app, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_LENGTH], "100");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(body.is_empty());

    let (status, headers, _) = get_with(&app, "/file/amateur/P/b.jpg", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "image/jpeg");
}

/// The `filename*` value of a `Content-Disposition`, decoded.
fn extended_name(value: &str) -> String {
    let encoded = value.split("filename*=UTF-8''").nth(1).unwrap();
    percent_decode_str(encoded)
        .decode_utf8()
        .unwrap()
        .into_owned()
}

/// The quoted `filename` value of a `Content-Disposition`.
fn plain_name(value: &str) -> &str {
    let start = value.find("filename=\"").unwrap() + "filename=\"".len();
    let rest = &value[start..];
    &rest[..rest.find('"').unwrap()]
}

#[tokio::test]
async fn downloads_are_attachments_named_after_the_file() {
    let name = "Ünï \"q\" ✓ (1).mp4";
    let rel = format!("pro/S/{name}");
    let app = app(&[(rel.clone(), 100)]);
    std::fs::write(app.media.join(&rel), numbered()).unwrap();

    let (status, headers, body) = get_with(&app, &views::url("/download", &rel), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, numbered());
    let value = headers[header::CONTENT_DISPOSITION].to_str().unwrap();
    assert!(value.starts_with("attachment; "), "{value}");
    assert_eq!(plain_name(value), "_n_ _q_ _ (1).mp4");
    assert_eq!(extended_name(value), name);

    // Ranges work there too (resuming a download).
    let (status, headers, _) = get_with(
        &app,
        &views::url("/download", &rel),
        &[(header::RANGE, "bytes=50-")],
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert!(headers.contains_key(header::CONTENT_DISPOSITION));
}

#[test]
fn attachment_names_cannot_break_out_of_the_header() {
    for name in [
        "plain.mp4",
        "with space.mp4",
        "quote\".mp4",
        "back\\slash.mp4",
        "semi;colon=x.mp4",
        "crlf\r\nSet-Cookie: x=1.mp4",
        "tab\tand\0nul.mp4",
        "日本語.mp4",
        "emoji 🎬.mp4",
        "%41 percent.mp4",
        "",
    ] {
        let value = attachment(name).unwrap_or_else(|| panic!("{name:?} has no header"));
        let value: &HeaderValue = &value;
        let text = value.to_str().expect("ASCII only");
        assert!(text.starts_with("attachment; filename=\""), "{text}");
        assert!(!text.contains(['\r', '\n', '\0']), "{text}");
        // The quoted name holds no quote or backslash: nothing can end it early.
        let quoted = plain_name(text);
        assert!(!quoted.contains(['"', '\\']), "{text}");
        assert_eq!(quoted.chars().count(), name.chars().count(), "{text}");
        assert_eq!(extended_name(text), name, "{text}");
    }
}

#[tokio::test]
async fn home_page_counts_each_section_and_assets_have_their_types() {
    let app = app(&[
        ("pro/S1/a.mp4".to_owned(), 1),
        ("pro/S1/b.mp4".to_owned(), 1),
        ("pro/S2/c.jpg".to_owned(), 1),
        ("amateur/P/d.jpg".to_owned(), 1),
    ]);
    let (status, body, ctype) = get(&app, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ctype.as_deref(), Some("text/html; charset=utf-8"));
    assert!(body.contains("3 items · 2 studios"), "{body}");
    assert!(body.contains("1 items · 1 people"), "{body}");

    for (uri, ctype, needle) in [
        ("/static/style.css", "text/css; charset=utf-8", "{"),
        (
            "/static/editor.js",
            "text/javascript; charset=utf-8",
            "function",
        ),
        (
            "/static/status.js",
            "text/javascript; charset=utf-8",
            "function",
        ),
        (
            "/static/browse.js",
            "text/javascript; charset=utf-8",
            "function",
        ),
        (
            "/static/preview.js",
            "text/javascript; charset=utf-8",
            "function",
        ),
    ] {
        let (status, body, got) = get(&app, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(got.as_deref(), Some(ctype), "{uri}");
        assert!(body.contains(needle), "{uri}");
    }
    let (status, body, _) = get(&app, "/no/such/page").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("Not found"), "{body}");
}

#[tokio::test]
async fn amateur_section_browses_like_pro() {
    let app = app(&[
        ("amateur/P/a.jpg".to_owned(), 1),
        ("amateur/P/Set/b.jpg".to_owned(), 1),
    ]);
    let (status, body, _) = get(&app, "/amateur").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#"href="/amateur/P""#), "{body}");
    let (status, body, _) = get(&app, "/amateur/P").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        cards(&body),
        [r"/amateur/P/Set".to_owned(), view("amateur/P/a.jpg"),],
        "{body}"
    );
    let (status, _, _) = get(&app, "/amateur/Nobody").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
