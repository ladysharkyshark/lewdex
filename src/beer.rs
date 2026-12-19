//! Beer CSS (<https://www.beercss.com>, MIT), the UI framework (#84), and
//! the Material Symbols icon font it ships (Apache-2.0).
//!
//! Both are vendored under `static/vendor/beercss/` (see `VERSION.md`
//! there) and compiled into the binary: no CDN and no build step. The URLs
//! carry the version, so browsers may keep them for good; a new version is a
//! new URL.

use axum::{
    Router,
    http::{HeaderValue, header},
    response::IntoResponse,
    routing::get,
};
use maud::{Html, html};

/// The vendored Beer CSS release: the URLs below carry it. Bump them all
/// together with the files.
#[cfg(test)]
const VERSION: &str = "5.0.3";

/// Where pages link the stylesheet. The icon font sits next to it, because
/// the stylesheet names it by a relative URL.
pub const CSS_URL: &str = "/static/vendor/beercss/5.0.3/beer.min.css";
const FONT_URL: &str = "/static/vendor/beercss/5.0.3/material-symbols-outlined.woff2";

const CSS: &str = include_str!("../static/vendor/beercss/beer.min.css");
const FONT: &[u8] = include_bytes!("../static/vendor/beercss/material-symbols-outlined.woff2");

/// The URL names the exact version, so the file behind it never changes.
const FOREVER: HeaderValue = HeaderValue::from_static("public, max-age=31536000, immutable");

pub fn router() -> Router {
    Router::new()
        .route(
            CSS_URL,
            get(|| async {
                (
                    [
                        (
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("text/css; charset=utf-8"),
                        ),
                        (header::CACHE_CONTROL, FOREVER),
                    ],
                    CSS,
                )
                    .into_response()
            }),
        )
        .route(
            FONT_URL,
            get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, HeaderValue::from_static("font/woff2")),
                        (header::CACHE_CONTROL, FOREVER),
                    ],
                    FONT,
                )
                    .into_response()
            }),
        )
}

/// A Material Symbols icon: Beer's `<i>` holding the symbol's ligature name
/// (`"movie"`, `"account_circle"`, … see <https://fonts.google.com/icons>).
/// Decorative: the button or link around it carries the accessible name.
pub fn icon(name: &str) -> Html {
    html! { i aria-hidden="true" { (name) } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_carry_the_version() {
        assert!(CSS_URL.contains(&format!("/{VERSION}/")));
        assert!(FONT_URL.contains(&format!("/{VERSION}/")));
        // The stylesheet finds the font by a URL relative to its own.
        let font = FONT_URL.rsplit('/').next().unwrap();
        assert!(CSS.contains(&format!("url({font})")));
        assert_eq!(
            CSS_URL.rsplit_once('/').unwrap().0,
            FONT_URL.rsplit_once('/').unwrap().0
        );
    }

    #[test]
    fn vendored_files_are_the_pinned_ones() {
        let note = include_str!("../static/vendor/beercss/VERSION.md");
        assert!(note.contains(&format!("**{VERSION}**")));
        assert_eq!(&FONT[..4], b"wOF2");
        // No CDN fallback left in the stylesheet (see VERSION.md).
        assert!(!CSS.contains("http://") && !CSS.contains("https://"));
    }

    /// #92: our stylesheets use Beer's colour tokens; the pre-Beer names
    /// are gone.
    #[test]
    fn our_css_uses_beer_tokens_only() {
        for (name, css) in [
            ("style.css", include_str!("../static/style.css")),
            ("search.css", include_str!("../static/search.css")),
        ] {
            for old in [
                "--bg)",
                "--panel)",
                "--panel2)",
                "--text)",
                "--muted)",
                "--accent)",
                "--accent-ink)",
                "--border)",
                "--thumb-stripe1)",
                "--thumb-stripe2)",
            ] {
                assert!(
                    !css.contains(&format!("var({old}")),
                    "{name} uses var({old}"
                );
            }
        }
    }
}
