//! The request limits and pacing through the real router.

use std::net::SocketAddr;

use axum::extract::ConnectInfo;

use super::*;
use crate::{
    clock::{ManualTicker, Ticker},
    limits::{Config, Limiter},
};

/// A GET from `peer`, as the server would pass it on.
async fn get_from(
    app: &TestApp,
    peer: &str,
    uri: &str,
    headers: &[(header::HeaderName, &str)],
) -> (StatusCode, header::HeaderMap, Vec<u8>) {
    let mut req = Request::get(uri).header(header::HOST, "localhost");
    for (k, v) in headers {
        req = req.header(k, *v);
    }
    let mut req = req.body(Body::empty()).unwrap();
    let peer: SocketAddr = peer.parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(peer));
    let resp = call(app, req).await;
    let (parts, body) = resp.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (parts.status, parts.headers, body.to_vec())
}

/// `app` with tight limits on a hand-moved clock, and nobody exempt by
/// identity (the test app signs every request in as an admin).
fn limited(app: TestApp, config: Config) -> (TestApp, Arc<ManualTicker>) {
    limited_with(app, config, Arc::new(|_| false))
}

fn limited_with(
    mut app: TestApp,
    config: Config,
    exempt: crate::limits::Exemption,
) -> (TestApp, Arc<ManualTicker>) {
    let ticker = Arc::new(ManualTicker::default());
    let shared: Arc<dyn Ticker> = Arc::<ManualTicker>::clone(&ticker);
    app.state.limiter = Arc::new(Limiter::new(config, shared).exempting(exempt));
    (app, ticker)
}

fn tight() -> Config {
    Config {
        guest_rps: 1.0,
        guest_burst: 2,
        ..Config::default()
    }
}

#[tokio::test]
async fn signed_in_users_are_not_limited_and_strangers_are() {
    let (mut app, _) = limited_with(app(&[]), tight(), Arc::new(crate::limits::signed_in));
    app.identity = Some(crate::testutil::member(false));
    for _ in 0..20 {
        assert_eq!(get_from(&app, GUEST, "/", &[]).await.0, StatusCode::OK);
    }
    // A stranger is sent to log in, and that counts too.
    app.identity = None;
    for _ in 0..2 {
        let status = get_from(&app, GUEST, "/", &[]).await.0;
        assert_ne!(status, StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(
        get_from(&app, GUEST, "/", &[]).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

const GUEST: &str = "198.51.100.7:5000";

#[tokio::test]
async fn a_guest_over_the_limit_gets_429_with_the_usual_headers() {
    let (app, ticker) = limited(app(&[("pro/S/a.mp4".to_owned(), 10)]), tight());
    for _ in 0..2 {
        assert_eq!(get_from(&app, GUEST, "/", &[]).await.0, StatusCode::OK);
    }
    let (status, headers, body) = get_from(&app, GUEST, "/file/pro/S/a.mp4", &[]).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(headers[header::RETRY_AFTER], "1");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert!(String::from_utf8(body).unwrap().contains("Too many"));
    ticker.advance(Duration::from_secs(1));
    assert_eq!(
        get_from(&app, GUEST, "/file/pro/S/a.mp4", &[]).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn local_requests_are_not_limited() {
    let (app, _) = limited(
        app(&[]),
        Config {
            guest_rps: 1.0,
            guest_burst: 1,
            ..Config::default()
        },
    );
    for _ in 0..20 {
        assert_eq!(
            get_from(&app, "127.0.0.1:5000", "/", &[]).await.0,
            StatusCode::OK
        );
        assert_eq!(
            get_from(&app, "[::1]:5000", "/", &[]).await.0,
            StatusCode::OK
        );
    }
}

#[tokio::test]
async fn a_bad_host_is_refused_without_spending_the_limit() {
    let (app, _) = limited(
        app(&[]),
        Config {
            guest_rps: 1.0,
            guest_burst: 1,
            ..Config::default()
        },
    );
    for _ in 0..3 {
        let mut req = Request::get("/")
            .header(header::HOST, "evil.example")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(GUEST.parse::<SocketAddr>().unwrap()));
        assert_eq!(
            call(&app, req).await.status(),
            StatusCode::MISDIRECTED_REQUEST
        );
    }
    assert_eq!(get_from(&app, GUEST, "/", &[]).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_paced_file_still_arrives_whole_and_seekable() {
    let (app, _) = limited(app(&[("pro/S/a.mp4".to_owned(), 0)]), Config::default());
    let content: Vec<u8> = (0..=255).cycle().take(300_000).collect();
    std::fs::write(app.media.join("pro/S/a.mp4"), &content).unwrap();
    let uri = "/file/pro/S/a.mp4";
    let (status, headers, body) = get_from(&app, GUEST, uri, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_LENGTH], "300000");
    assert_eq!(headers[header::CACHE_CONTROL], "private");
    assert!(body == content, "whole file");
    let (status, headers, body) =
        get_from(&app, GUEST, uri, &[(header::RANGE, "bytes=1000-1999")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers[header::CONTENT_RANGE], "bytes 1000-1999/300000");
    assert!(body == content[1000..2000]);
    let (status, headers, _) = get_from(&app, GUEST, "/download/pro/S/a.mp4", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.contains_key(header::CONTENT_DISPOSITION));
}
