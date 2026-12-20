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

#[tokio::test]
async fn files_are_served_with_ranges_and_revalidation() {
    let app = app(&[
        ("pro/S/a.mp4".to_owned(), 100),
        ("amateur/P/b.jpg".to_owned(), 3),
    ]);
    std::fs::write(app.media.join("pro/S/a.mp4"), numbered()).unwrap();
    let uri = "/file/pro/S/a.mp4";

    let Resp {
        status,
        headers,
        bytes: body,
        ..
    } = app.get(uri).send().await;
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
    let Resp {
        status,
        headers,
        bytes: body,
        ..
    } = app
        .get(uri)
        .header(header::RANGE, "bytes=10-19")
        .send()
        .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers[header::CONTENT_RANGE], "bytes 10-19/100");
    assert_eq!(body, numbered()[10..20]);
    let Resp {
        status,
        bytes: body,
        ..
    } = app.get(uri).header(header::RANGE, "bytes=-5").send().await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, numbered()[95..]);
    let Resp {
        status, headers, ..
    } = app
        .get(uri)
        .header(header::RANGE, "bytes=200-")
        .send()
        .await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(headers[header::CONTENT_RANGE], "bytes */100");

    // A browser holding the file is told so.
    let Resp {
        status,
        bytes: body,
        ..
    } = app
        .get(uri)
        .header(header::IF_NONE_MATCH, &etag)
        .send()
        .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    let Resp { status, .. } = app
        .get(uri)
        .header(header::IF_MODIFIED_SINCE, &modified)
        .send()
        .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    let Resp { status, .. } = app
        .get(uri)
        .header(header::IF_NONE_MATCH, "\"other\"")
        .send()
        .await;
    assert_eq!(status, StatusCode::OK);

    // HEAD answers without a body.
    let resp = app.req(Method::HEAD, uri).send().await;
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(resp.headers[header::CONTENT_LENGTH], "100");
    assert!(resp.bytes.is_empty());

    let Resp {
        status, headers, ..
    } = app.get("/file/amateur/P/b.jpg").send().await;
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

    let Resp {
        status,
        headers,
        bytes: body,
        ..
    } = app.get(&views::url("/download", &rel)).send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, numbered());
    let value = headers[header::CONTENT_DISPOSITION].to_str().unwrap();
    assert!(value.starts_with("attachment; "), "{value}");
    assert_eq!(plain_name(value), "_n_ _q_ _ (1).mp4");
    assert_eq!(extended_name(value), name);

    // Ranges work there too (resuming a download).
    let Resp {
        status, headers, ..
    } = app
        .get(&views::url("/download", &rel))
        .header(header::RANGE, "bytes=50-")
        .send()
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
async fn assets_have_their_types() {
    let app = app(&[
        ("pro/S1/a.mp4".to_owned(), 1),
        ("pro/S1/b.mp4".to_owned(), 1),
        ("pro/S2/c.jpg".to_owned(), 1),
        ("amateur/P/d.jpg".to_owned(), 1),
    ]);
    let Resp {
        status,
        content_type: ctype,
        ..
    } = app.get("/").send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ctype.as_deref(), Some("text/html; charset=utf-8"));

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
            "/static/foryou.js",
            "text/javascript; charset=utf-8",
            "infiniteScroll",
        ),
        (
            "/static/preview.js",
            "text/javascript; charset=utf-8",
            "function",
        ),
        ("/static/search.js", "text/javascript; charset=utf-8", ""),
        ("/static/scroll.js", "text/javascript; charset=utf-8", ""),
        ("/static/userdata.js", "text/javascript; charset=utf-8", ""),
        ("/static/search.css", "text/css; charset=utf-8", "{"),
        (
            "/static/vendor/air-datepicker/air-datepicker.js",
            "text/javascript; charset=utf-8",
            "",
        ),
        (
            "/static/vendor/air-datepicker/air-datepicker.css",
            "text/css; charset=utf-8",
            "{",
        ),
    ] {
        let Resp {
            status,
            body,
            content_type: got,
            ..
        } = app.get(uri).send().await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(got.as_deref(), Some(ctype), "{uri}");
        assert!(!body.is_empty() && body.contains(needle), "{uri}");
    }
    let Resp { status, body, .. } = app.get("/no/such/page").send().await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("Not found"), "{body}");
}

#[tokio::test]
async fn amateur_section_browses_like_pro() {
    let app = app(&[
        ("amateur/P/a.jpg".to_owned(), 1),
        ("amateur/P/Set/b.jpg".to_owned(), 1),
    ]);
    let Resp { status, body, .. } = app.get("/amateur").send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#"href="/amateur/P""#), "{body}");
    let Resp { status, body, .. } = app.get("/amateur/P").send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        cards(&body),
        [r"/amateur/P/Set".to_owned(), view("amateur/P/a.jpg"),],
        "{body}"
    );
    let Resp { status, .. } = app.get("/amateur/Nobody").send().await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
