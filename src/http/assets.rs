//! The app's own static files: one table, compiled into the binary, served
//! by one handler.
//!
//! Every answer carries an ETag (XXH3-64 of the body, worked out once when
//! the router is built), and a request whose `If-None-Match` names it gets
//! `304 Not Modified`. App files are `no-cache`: the browser keeps them but
//! asks each time, so a new build shows at once. Vendored files whose URL
//! names their version are `immutable` instead.

use axum::{
    Router,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use xxhash_rust::xxh3::xxh3_64;

use crate::beer;

const JS: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
const WOFF2: &str = "font/woff2";

/// Ask every time; answer 304 when nothing changed.
const REVALIDATE: &str = "no-cache";
/// The URL names the exact version, so the file behind it never changes.
const FOREVER: &str = "public, max-age=31536000, immutable";

struct Asset {
    url: &'static str,
    mime: &'static str,
    cache: &'static str,
    body: &'static [u8],
}

/// Rows are `url, mime, cache, file under static/;`.
macro_rules! assets {
    ($($url:expr, $mime:expr, $cache:expr, $file:literal;)*) => {
        const ASSETS: &[Asset] = &[$(Asset {
            url: $url,
            mime: $mime,
            cache: $cache,
            body: include_bytes!(concat!("../../static/", $file)),
        },)*];
    };
}

assets! {
    "/static/style.css", CSS, REVALIDATE, "style.css";
    "/static/browse.js", JS, REVALIDATE, "browse.js";
    "/static/editor.js", JS, REVALIDATE, "editor.js";
    "/static/foryou.js", JS, REVALIDATE, "foryou.js";
    "/static/header.js", JS, REVALIDATE, "header.js";
    "/static/preview.js", JS, REVALIDATE, "preview.js";
    "/static/share.js", JS, REVALIDATE, "share.js";
    "/static/status.js", JS, REVALIDATE, "status.js";
    "/static/userdata.js", JS, REVALIDATE, "userdata.js";
    "/static/search.js", JS, REVALIDATE, "search.js";
    "/static/scroll.js", JS, REVALIDATE, "scroll.js";
    "/static/search.css", CSS, REVALIDATE, "search.css";
    "/static/vendor/air-datepicker/air-datepicker.js", JS, REVALIDATE,
        "vendor/air-datepicker/air-datepicker.js";
    "/static/vendor/air-datepicker/air-datepicker.css", CSS, REVALIDATE,
        "vendor/air-datepicker/air-datepicker.css";
    beer::CSS_URL, CSS, FOREVER, "vendor/beercss/beer.min.css";
    beer::FONT_URL, WOFF2, FOREVER, "vendor/beercss/material-symbols-outlined.woff2";
}

/// Every asset at its URL. Public: pages load these before anyone signs in.
pub fn router() -> Router {
    ASSETS.iter().fold(Router::new(), |router, asset| {
        let etag = HeaderValue::try_from(format!("\"{:016x}\"", xxh3_64(asset.body)))
            .expect("hex digits are a valid header value");
        router.route(
            asset.url,
            get(move |headers: HeaderMap| async move { serve(asset, &etag, &headers) }),
        )
    })
}

fn serve(asset: &'static Asset, etag: &HeaderValue, headers: &HeaderMap) -> Response {
    let cache = [
        (header::ETAG, etag.clone()),
        (header::CACHE_CONTROL, HeaderValue::from_static(asset.cache)),
    ];
    // RFC 9110 §13.1.2: a weak comparison, over a comma-separated list or `*`.
    let fresh = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|tag| tag.trim())
        .any(|tag| tag == "*" || tag.trim_start_matches("W/").as_bytes() == etag.as_bytes());
    if fresh {
        return (StatusCode::NOT_MODIFIED, cache).into_response();
    }
    (
        cache,
        [(header::CONTENT_TYPE, HeaderValue::from_static(asset.mime))],
        asset.body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    async fn get(uri: &str, if_none_match: Option<&str>) -> Response {
        let mut req = Request::get(uri);
        if let Some(tag) = if_none_match {
            req = req.header(header::IF_NONE_MATCH, tag);
        }
        router()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[test]
    fn urls_are_unique() {
        let mut urls: Vec<_> = ASSETS.iter().map(|a| a.url).collect();
        urls.sort_unstable();
        urls.dedup();
        assert_eq!(urls.len(), ASSETS.len());
    }

    #[tokio::test]
    async fn a_matching_etag_gets_304() {
        let first = get("/static/style.css", None).await;
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(first.headers()[header::CACHE_CONTROL], "no-cache");
        let tag = first.headers()[header::ETAG].to_str().unwrap().to_owned();

        for sent in [
            tag.clone(),
            format!("W/{tag}"),
            format!("\"x\", {tag}"),
            "*".into(),
        ] {
            let again = get("/static/style.css", Some(&sent)).await;
            assert_eq!(again.status(), StatusCode::NOT_MODIFIED, "{sent}");
            assert_eq!(again.headers()[header::ETAG], tag.as_str());
        }
        let stale = get("/static/style.css", Some("\"0000\"")).await;
        assert_eq!(stale.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn versioned_vendor_files_are_immutable() {
        let resp = get(beer::FONT_URL, None).await;
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "font/woff2");
        assert!(
            resp.headers()[header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains("immutable")
        );
    }
}
