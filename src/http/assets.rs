//! The app's own static files: one table, compiled into the binary, served
//! by one handler.
//!
//! Our own files are served under [`url`], `/static/<version>/<file>`, where
//! the version is a hash of all of them: any change to any of them moves
//! every URL, so a browser or a proxy in front (Cloudflare rewrites
//! `Cache-Control` for browsers) can never mix files of two builds, and all
//! of them can be cached for good. Modules import each other relatively
//! (`./scroll.js`), so imports stay in the same version. Vendored files whose
//! URL already names their version keep that URL. Every answer also carries
//! an ETag (XXH3-64 of the body), and a request whose `If-None-Match` names
//! it gets `304 Not Modified`.

use std::sync::LazyLock;

use axum::{
    Router,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use xxhash_rust::xxh3::{Xxh3, xxh3_64};

use crate::{beer, http::reply::not_modified};

const JS: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
const WOFF2: &str = "font/woff2";
const SVG: &str = "image/svg+xml";

/// Every URL names the exact build of its file, so it never changes.
const FOREVER: &str = "public, max-age=31536000, immutable";

struct Asset {
    /// Ours: the file under `static/`, served at [`url`]. Vendored: the
    /// full URL, which names its version.
    path: &'static str,
    ours: bool,
    mime: &'static str,
    body: &'static [u8],
}

/// Rows are `ours|vendored path, mime, file under static/;`.
macro_rules! assets {
    ($($kind:ident $path:expr, $mime:expr, $file:literal;)*) => {
        const ASSETS: &[Asset] = &[$(Asset {
            path: $path,
            ours: assets!(@ $kind),
            mime: $mime,
            body: include_bytes!(concat!("../../static/", $file)),
        },)*];
    };
    (@ ours) => { true };
    (@ vendored) => { false };
}

assets! {
    ours "style.css", CSS, "style.css";
    ours "browse.js", JS, "browse.js";
    ours "editor.js", JS, "editor.js";
    ours "foryou.js", JS, "foryou.js";
    ours "header.js", JS, "header.js";
    ours "masonry.js", JS, "masonry.js";
    ours "preview.js", JS, "preview.js";
    ours "share.js", JS, "share.js";
    ours "status.js", JS, "status.js";
    ours "userdata.js", JS, "userdata.js";
    ours "search.js", JS, "search.js";
    ours "scroll.js", JS, "scroll.js";
    ours "search.css", CSS, "search.css";
    ours "logo.svg", SVG, "logo.svg";
    ours "vendor/air-datepicker/air-datepicker.js", JS, "vendor/air-datepicker/air-datepicker.js";
    ours "vendor/air-datepicker/air-datepicker.css", CSS, "vendor/air-datepicker/air-datepicker.css";
    vendored beer::CSS_URL, CSS, "vendor/beercss/beer.min.css";
    vendored beer::FONT_URL, WOFF2, "vendor/beercss/material-symbols-outlined.woff2";
}

/// The hash of all our files, names and contents.
static VERSION: LazyLock<String> = LazyLock::new(|| {
    let mut hash = Xxh3::new();
    for asset in ASSETS.iter().filter(|a| a.ours) {
        hash.update(asset.path.as_bytes());
        hash.update(asset.body);
    }
    format!("{:016x}", hash.digest())
});

/// Where our `file` (a path under `static/`, e.g. `style.css`) is served.
pub fn url(file: &str) -> String {
    format!("/static/{}/{file}", *VERSION)
}

/// Every asset at its URL. Public: pages load these before anyone signs in.
pub fn router() -> Router {
    ASSETS.iter().fold(Router::new(), |router, asset| {
        let etag = HeaderValue::try_from(format!("\"{:016x}\"", xxh3_64(asset.body)))
            .expect("hex digits are a valid header value");
        let at = if asset.ours {
            url(asset.path)
        } else {
            asset.path.to_owned()
        };
        router.route(
            &at,
            get(move |headers: HeaderMap| async move { serve(asset, &etag, &headers) }),
        )
    })
}

fn serve(asset: &'static Asset, etag: &HeaderValue, headers: &HeaderMap) -> Response {
    let cache = [
        (header::ETAG, etag.clone()),
        (header::CACHE_CONTROL, HeaderValue::from_static(FOREVER)),
    ];
    if not_modified(etag, headers) {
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
        let mut urls: Vec<_> = ASSETS.iter().map(|a| a.path).collect();
        urls.sort_unstable();
        urls.dedup();
        assert_eq!(urls.len(), ASSETS.len());
    }

    #[tokio::test]
    async fn a_matching_etag_gets_304() {
        let css = url("style.css");
        let first = get(&css, None).await;
        assert_eq!(first.status(), StatusCode::OK);
        let tag = first.headers()[header::ETAG].to_str().unwrap().to_owned();

        for sent in [
            tag.clone(),
            format!("W/{tag}"),
            format!("\"x\", {tag}"),
            "*".into(),
        ] {
            let again = get(&css, Some(&sent)).await;
            assert_eq!(again.status(), StatusCode::NOT_MODIFIED, "{sent}");
            assert_eq!(again.headers()[header::ETAG], tag.as_str());
        }
        let stale = get(&css, Some("\"0000\"")).await;
        assert_eq!(stale.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn every_url_names_its_version_and_is_immutable() {
        for uri in [url("style.css"), beer::FONT_URL.to_owned()] {
            let resp = get(&uri, None).await;
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            assert_eq!(resp.headers()[header::CACHE_CONTROL], FOREVER, "{uri}");
        }
        assert!(url("style.css").starts_with("/static/"));
        assert_ne!(url("style.css"), "/static/style.css");
        // Without the version there is nothing, so nothing stale can be kept.
        assert_eq!(
            get("/static/style.css", None).await.status(),
            StatusCode::NOT_FOUND
        );
    }
}
