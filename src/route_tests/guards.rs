//! The security layers and path checks, through the real router: path
//! traversal, the `Host` allowlist (DNS rebinding), the CSRF layer and the
//! headers every response carries.

use axum::http::HeaderValue;

use super::*;

/// A library with one servable file of each kind, plus files that exist on
/// disk but must never be served: a dotfile, a file of an unknown type, a
/// file in no section (at the media root) and one outside the media root.
fn hostile_app() -> TestApp {
    let app = app(&[
        ("pro/S/a.mp4".to_owned(), 3),
        ("amateur/P/b.jpg".to_owned(), 3),
        ("pro/S/.hidden.mp4".to_owned(), 3),
        ("pro/S/notes.txt".to_owned(), 3),
        ("loose.mp4".to_owned(), 3),
    ]);
    // Next to the media root, inside the test's temporary directory.
    std::fs::write(app.media.parent().unwrap().join("secret.mp4"), b"secret").unwrap();
    app
}

/// Every route that maps a URL path onto a file.
const FILE_ROUTES: [&str; 5] = ["/file", "/download", "/thumb", "/preview", "/view"];

#[tokio::test]
async fn paths_cannot_escape_the_library_or_reach_hidden_files() {
    let app = hostile_app();
    for route in ["/file", "/download", "/view"] {
        let Resp { status, .. } = app.get(&format!("{route}/pro/S/a.mp4")).send().await;
        assert_eq!(status, StatusCode::OK, "{route}: control");
    }
    for rel in [
        "pro/../../secret.mp4",
        "pro/S/../../../secret.mp4",
        "pro/%2e%2e/%2e%2e/secret.mp4",
        "pro/%2E%2E/%2E%2E/secret.mp4",
        "pro/S%2f..%2f..%2f..%2fsecret.mp4",
        "pro/S/%2e%2e%2f%2e%2e%2f..%2fsecret.mp4",
        "pro/S/..%5c..%5c..%5csecret.mp4",
        "pro/S%5c..%5c..%5csecret.mp4",
        "pro/S/a.mp4%00",
        "pro/S/a.mp4%00.jpg",
        "pro/S/.hidden.mp4",
        "pro/S/%2ehidden.mp4",
        "pro/./S/a.mp4",
        "pro//S/a.mp4",
        "pro/S/notes.txt",
        "pro/S",
        "pro",
        "loose.mp4",
        "/loose.mp4",
        "../secret.mp4",
        "%2e%2e/secret.mp4",
        "/etc/passwd",
        "pro/S/missing.mp4",
    ] {
        for route in FILE_ROUTES {
            let uri = format!("{route}/{rel}");
            let Resp {
                status,
                bytes: body,
                ..
            } = app.get(&uri).send().await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
            assert_ne!(body, b"secret", "{uri}");
            assert_ne!(body, [0, 0, 0], "{uri} served a file");
        }
    }
}

/// A GET for `/` with the given `Host` header.
async fn home_for_host(app: &TestApp, host: HeaderValue) -> (StatusCode, String) {
    let r = app.get("/").header(header::HOST, host).send().await;
    (r.status, r.body)
}

#[tokio::test]
async fn only_known_host_names_are_served() {
    let app = hostile_app();
    for host in [
        "localhost",
        "localhost:3000",
        "app.localhost",
        "127.0.0.1:3000",
        "192.168.1.5",
        "[::1]:3000",
        "vault.example",
        "VAULT.EXAMPLE.:8080",
    ] {
        let (status, _) = home_for_host(&app, HeaderValue::from_static(host)).await;
        assert_eq!(status, StatusCode::OK, "{host}");
    }
    for host in [
        "evil.example",
        "evil.example:3000",
        "localhost.evil.example",
        "127.0.0.1.nip.io",
        "vault.example.evil.example",
        "[evil]",
        "",
    ] {
        let (status, body) = home_for_host(&app, HeaderValue::from_static(host)).await;
        assert_eq!(status, StatusCode::MISDIRECTED_REQUEST, "{host}");
        assert!(body.contains("ALLOWED_HOSTS"), "{body}");
    }
    // A Host header that is not text is refused, not waved through.
    let bad = HeaderValue::from_bytes(b"vault.\xffexample").unwrap();
    let (status, _) = home_for_host(&app, bad).await;
    assert_eq!(status, StatusCode::MISDIRECTED_REQUEST);
}

#[tokio::test]
async fn the_host_guard_also_reads_the_uri_authority_and_covers_the_api() {
    let app = hostile_app();
    let send_uri = async |uri: &str| app.get(uri).without(header::HOST).send().await.status;
    // HTTP/2 carries the host in the URI instead of a header.
    assert_eq!(send_uri("http://localhost:3000/").await, StatusCode::OK);
    assert_eq!(
        send_uri("http://evil.example/").await,
        StatusCode::MISDIRECTED_REQUEST
    );
    // HTTP/1.0 scripts may send no host at all.
    assert_eq!(send_uri("/").await, StatusCode::OK);

    // The guard runs before the API's own checks.
    let r = app
        .req(Method::PUT, "/api/meta/pro/S/a.mp4")
        .header(header::HOST, "evil.example")
        .send()
        .await;
    assert_eq!(r.status, StatusCode::MISDIRECTED_REQUEST);
}

#[tokio::test]
async fn every_response_carries_the_security_headers() {
    let app = hostile_app();
    let check = |what: &str, headers: &header::HeaderMap| {
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "{what}");
        assert_eq!(
            headers[header::CONTENT_SECURITY_POLICY],
            crate::security::CSP,
            "{what}"
        );
        assert_eq!(
            headers["x-robots-tag"], "noindex, nofollow, noarchive",
            "{what}"
        );
    };
    let css = crate::http::assets::url("style.css");
    for uri in [
        "/",
        "/pro/S",
        "/file/pro/S/a.mp4",
        &css,
        "/robots.txt",
        "/no/such/page",
        "/api/meta/pro/S/missing.mp4",
        "/search?q=a",
    ] {
        let Resp { headers, .. } = app.get(uri).send().await;
        check(uri, &headers);
    }
    let r = app
        .get("/")
        .header(header::HOST, "evil.example")
        .send()
        .await;
    check("refused host", &r.headers);
}

/// A mutating API request with exactly these headers (plus `Host: localhost`).
async fn mutate(app: &TestApp, method: Method, uri: &str, headers: &[(&str, &str)]) -> StatusCode {
    let mut req = app
        .req(method, uri)
        .header(header::HOST, "localhost:3000")
        .json(&serde_json::json!({ "metadata": {} }));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    req.send().await.status
}

#[tokio::test]
async fn cross_site_writes_are_refused_everywhere() {
    let mut app = hostile_app();
    app.state.policy = Policy { editing: true };
    let meta = "/api/meta/pro/S/a.mp4";
    for (method, uri) in [
        (Method::PUT, meta),
        (Method::POST, "/api/cover-stage"),
        (Method::POST, "/api/cover-generate/still/pro/S/a.mp4"),
        (Method::DELETE, meta),
        (Method::POST, "/api/rating"),
        (Method::POST, "/api/tasks/rescan/run"),
        (Method::POST, "/admin/sections"),
        (Method::POST, "/logout"),
        // No such route: refused before routing all the same.
        (Method::POST, "/no/such/route"),
    ] {
        for headers in [
            &[("sec-fetch-site", "cross-site")][..],
            &[("sec-fetch-site", "same-site")][..],
            &[
                ("sec-fetch-site", "cross-site"),
                ("origin", "http://localhost:3000"),
            ][..],
            // Browsers too old for Sec-Fetch-Site: Origin must match Host.
            &[("origin", "http://evil.example")][..],
            &[("origin", "http://localhost:3001")][..],
            &[("origin", "null")][..],
        ] {
            assert_eq!(
                mutate(&app, method.clone(), uri, headers).await,
                StatusCode::FORBIDDEN,
                "{method} {uri} {headers:?}"
            );
        }
    }
    // Past the layer (the placeholder file then can't be edited).
    for headers in [
        // Not a browser.
        &[][..],
        &[("sec-fetch-site", "same-origin")][..],
        // Typed into the address bar or a bookmark.
        &[("sec-fetch-site", "none")][..],
        &[("origin", "http://localhost:3000")][..],
        &[
            ("sec-fetch-site", "same-origin"),
            ("origin", "http://localhost:3000"),
        ][..],
    ] {
        let status = mutate(&app, Method::PUT, meta, headers).await;
        assert_ne!(status, StatusCode::FORBIDDEN, "{headers:?}");
    }
    // Reads are never refused, whoever links to them.
    let Resp { status, .. } = app
        .get(meta)
        .header("sec-fetch-site", "cross-site")
        .send()
        .await;
    assert_ne!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn edits_are_refused_while_editing_is_off() {
    let app = hostile_app();
    assert!(!app.state.policy.editing);
    assert_eq!(
        mutate(&app, Method::PUT, "/api/meta/pro/S/a.mp4", &[]).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        mutate(&app, Method::POST, "/api/cover-stage", &[]).await,
        StatusCode::FORBIDDEN
    );
    let Resp { status, .. } = app
        .get("/api/cover-stage/0123456789abcdef0123456789abcdef")
        .send()
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// The policy only allows the app's own files, so a page with an inline
/// script, an inline style or an event-handler attribute would silently
/// break under it.
#[tokio::test]
async fn pages_have_nothing_inline_the_csp_would_block() {
    let app = hostile_app();
    for uri in [
        "/",
        "/pro",
        "/pro/S",
        "/view/pro/S/a.mp4",
        "/view/amateur/P/b.jpg",
        "/search?q=a",
        "/search",
        "/no/such/page",
    ] {
        let Resp { bytes: body, .. } = app.get(uri).send().await;
        let html = String::from_utf8_lossy(&body).to_ascii_lowercase();
        for (at, _) in html.match_indices("<script") {
            let tag = &html[at..at + html[at..].find('>').unwrap()];
            assert!(tag.contains(" src="), "{uri}: inline script {tag}");
        }
        assert!(!html.contains("<style"), "{uri}: inline style element");
        assert!(!html.contains(" style="), "{uri}: style attribute");
        assert!(!html.contains("javascript:"), "{uri}: javascript: URL");
        for (at, _) in html.match_indices(" on") {
            let rest = &html[at + 3..];
            let name: String = rest.chars().take_while(char::is_ascii_alphabetic).collect();
            assert!(
                !(rest[name.len()..].starts_with('=') && !name.is_empty()),
                "{uri}: event handler attribute on{name}"
            );
        }
    }
}

#[tokio::test]
async fn robots_txt_disallows_everything() {
    let app = hostile_app();
    let Resp {
        status,
        headers,
        bytes: body,
        ..
    } = app.get("/robots.txt").send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");
    assert_eq!(body, b"User-agent: *\nDisallow: /\n");
}

#[test]
fn the_request_span_leaves_secrets_out_of_paths() {
    for (path, logged) in [
        ("/setup/AbC-dEf_123", "/setup/…"),
        ("/setup/", "/setup/…"),
        ("/pass/ID/SECRET", "/pass/…"),
        ("/pass", "/pass"),
        ("/setup", "/setup"),
        ("/pro/S/a.mp4", "/pro/S/a.mp4"),
        ("/passages/x", "/passages/x"),
    ] {
        assert_eq!(crate::logged_path(path), logged, "{path}");
    }
}
