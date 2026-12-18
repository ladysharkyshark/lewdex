//! Who may do what. Authentication itself lives in the `vaultauth` crate;
//! this is where its [`Identity`] meets the app.
//!
//! * [`guard`] covers the whole router (inside `vaultauth`'s layers): it
//!   sends strangers to the login page, refuses cross-site writes, and
//!   attaches a [`Principal`] to every request;
//! * handlers never decide on their own: they ask the principal
//!   (`can_view`, `can_edit`, `can_manage_tasks`);
//! * mutating requests must carry `X-PornVault-Request` (a header a
//!   cross-site form cannot send, and one that forces a CORS preflight for
//!   cross-site scripts) and, if the browser sent `Origin`, it must match
//!   `Host`. The login and account forms can't send the header; `vaultauth`
//!   checks their `Origin` instead.

use axum::{
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use std::sync::Arc;

use vaultauth::{Identity, Users};

use crate::{
    sections::{self, Sections},
    views::{self, Viewer},
};

/// The identity of a request, and what it may do.
#[derive(Clone, Debug)]
pub struct Principal(Identity, Arc<Sections>);

impl Principal {
    pub fn new(identity: Identity, sections: Arc<Sections>) -> Principal {
        Principal(identity, sections)
    }

    pub fn identity(&self) -> &Identity {
        &self.0
    }

    /// May this principal see `rel` (a library path) and its metadata?
    /// Decided by the visibility of its section (first segment).
    pub fn can_view(&self, rel: &str) -> bool {
        sections::section_of(rel).is_some_and(|s| self.1.get(s).admits(&self.0))
    }

    /// The sections this principal may see, or `None` for all of them.
    pub fn visible_sections(&self) -> Option<Vec<String>> {
        self.1.visible_to(&self.0)
    }

    /// May this principal modify metadata for `rel`? Admins, while editing
    /// is on.
    pub fn can_edit(&self, policy: &Policy, _rel: &str) -> bool {
        policy.editing && self.0.is_admin()
    }

    /// May this principal see background tasks and start them? Admins.
    pub fn can_manage_tasks(&self) -> bool {
        self.0.is_admin()
    }
}

/// Deployment-level switches.
#[derive(Clone, Debug)]
pub struct Policy {
    /// Whether metadata edits are accepted at all (by admins).
    pub editing: bool,
}

impl Policy {
    /// `EDITING=on|off` (default `on`): an off switch for metadata edits.
    pub fn from_env() -> Policy {
        Policy::from_setting(std::env::var("EDITING").ok().as_deref())
    }

    /// [`Policy::from_env`] for a given `EDITING` value (`None` when unset).
    pub fn from_setting(setting: Option<&str>) -> Policy {
        let editing = match setting.map(|s| s.trim().to_ascii_lowercase()) {
            None => true,
            Some(v) => match v.as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                other => {
                    tracing::warn!(
                        value = other,
                        "EDITING is on or off; treating it as on (only admins can edit)"
                    );
                    true
                }
            },
        };
        Policy { editing }
    }
}

pub const CSRF_HEADER: &str = "x-pornvault-request";

/// What [`guard`] needs.
#[derive(Clone, Debug)]
pub struct Guard {
    /// For the name in the page header.
    pub users: Users,
    pub sections: Arc<Sections>,
}

/// Paths of `vaultauth`'s forms, which check `Origin` themselves.
fn auth_form(path: &str) -> bool {
    matches!(
        path,
        "/login" | "/logout" | "/account" | "/admin/users" | "/admin/sections"
    ) || ["/setup/", "/account/", "/admin/users/"]
        .iter()
        .any(|p| path.starts_with(p))
}

/// What a request with no login and no guest pass may still reach: the
/// login and setup pages and the stylesheet and scripts they use.
pub fn stranger_may(req: &Request) -> bool {
    let path = req.uri().path();
    matches!(path, "/login" | "/logout")
        || path.starts_with("/setup/")
        || path.starts_with("/static/")
}

/// Where a stranger is sent to log in, coming back to `uri` afterwards.
fn login_redirect(uri: &Uri) -> Response {
    let back = uri.path_and_query().map_or("/", |p| p.as_str());
    if back == "/" {
        return Redirect::to("/login").into_response();
    }
    let next: String = form_urlencoded::byte_serialize(back.as_bytes()).collect();
    Redirect::to(&format!("/login?next={next}")).into_response()
}

/// Routes whose path after a prefix is a library path.
const PATH_ROUTES: [&str; 8] = [
    "/view/",
    "/file/",
    "/download/",
    "/thumb/",
    "/preview/",
    "/cover/",
    "/cover-preview/",
    "/api/meta/",
];

/// The library path a request is about, still percent-encoded: the rest of
/// a [`PATH_ROUTES`] path, the path after a variant segment for
/// `/api/cover-generate/<variant>/`, or the browse path itself
/// (`/pro/...`). Other routes (`/`, `/search`, `/api/status`, ...) have
/// none, and filter what they list themselves.
fn library_path(path: &str) -> Option<&str> {
    if let Some(rest) = PATH_ROUTES.iter().find_map(|p| path.strip_prefix(p)) {
        return Some(rest);
    }
    if let Some(rest) = path.strip_prefix("/api/cover-generate/") {
        return Some(rest.split_once('/').map_or("", |(_, rel)| rel));
    }
    let first = path.trim_start_matches('/').split('/').next().unwrap_or("");
    matches!(first, crate::library::PRO | crate::library::AMATEUR).then_some(path)
}

/// Whether `identity` may see the section of `rel` (percent-encoded). A
/// path whose section can't be decoded or named is refused: the route
/// would find nothing there anyway.
fn section_visible(sections: &Sections, identity: &Identity, rel: &str) -> bool {
    let Some(first) = rel.split('/').find(|s| !s.is_empty()) else {
        return false;
    };
    let Ok(decoded) = percent_encoding::percent_decode_str(first).decode_utf8() else {
        return false;
    };
    sections::section_of(&decoded).is_some_and(|s| sections.get(s).admits(identity))
}

/// Middleware for the whole router.
pub async fn guard(State(g): State<Guard>, mut req: Request, next: Next) -> Response {
    let identity = req
        .extensions()
        .get::<Identity>()
        .cloned()
        .unwrap_or_default();
    let path = req.uri().path().to_owned();
    let mutating = !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if mutating && !auth_form(&path) && !same_origin_request(req.headers()) {
        tracing::warn!(
            method = %req.method(),
            path = %path,
            origin = ?req.headers().get(header::ORIGIN),
            has_header = req.headers().contains_key(CSRF_HEADER),
            "refused a cross-site or malformed request"
        );
        return (StatusCode::FORBIDDEN, "cross-site or malformed request").into_response();
    }
    if identity.is_stranger() && !stranger_may(&req) {
        // Pages send the browser to log in; the API and writes just refuse.
        return if mutating || path.starts_with("/api/") {
            (StatusCode::UNAUTHORIZED, "log in first").into_response()
        } else {
            login_redirect(req.uri())
        };
    }
    if let Some(rel) = library_path(&path)
        && !section_visible(&g.sections, &identity, rel)
    {
        tracing::debug!(path = %path, "hidden section");
        return (StatusCode::NOT_FOUND, views::not_found()).into_response();
    }
    let viewer = Viewer {
        user: identity.is_user(),
        name: identity
            .user_id()
            .and_then(|id| g.users.get(id))
            .map(|a| a.username),
        admin: identity.is_admin(),
        guest: matches!(identity, Identity::Guest { .. }),
        sections: g.sections.visible_to(&identity),
    };
    req.extensions_mut()
        .insert(Principal::new(identity, Arc::clone(&g.sections)));
    views::VIEWER.scope(viewer, next.run(req)).await
}

fn same_origin_request(h: &HeaderMap) -> bool {
    if !h.contains_key(CSRF_HEADER) {
        return false;
    }
    match (h.get(header::ORIGIN), h.get(header::HOST)) {
        (Some(origin), Some(host)) => {
            let (Ok(origin), Ok(host)) = (origin.to_str(), host.to_str()) else {
                return false;
            };
            origin
                .split_once("://")
                .is_some_and(|(_, authority)| authority.eq_ignore_ascii_case(host))
        }
        // Non-browser clients (curl, scripts) send no Origin; the custom header is the gate.
        (None, _) => true,
        (Some(_), None) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(items: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in items {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn requires_custom_header_and_matching_origin() {
        assert!(!same_origin_request(&headers(&[])));
        assert!(same_origin_request(&headers(&[(CSRF_HEADER, "1")])));
        assert!(same_origin_request(&headers(&[
            (CSRF_HEADER, "1"),
            ("origin", "http://localhost:3000"),
            ("host", "localhost:3000"),
        ])));
        assert!(!same_origin_request(&headers(&[
            (CSRF_HEADER, "1"),
            ("origin", "http://evil.example"),
            ("host", "localhost:3000"),
        ])));
    }

    #[test]
    fn editing_is_an_off_switch() {
        let editing = |setting| Policy::from_setting(setting).editing;
        assert!(editing(None));
        for on in ["1", "true", "YES", " on ", "auto", "whatever"] {
            assert!(editing(Some(on)), "{on}");
        }
        for off in ["0", "false", "No", "OFF "] {
            assert!(!editing(Some(off)), "{off}");
        }
    }

    fn sections(pro: sections::Visibility) -> (tempfile::TempDir, Arc<Sections>) {
        let tmp = crate::testutil::scratch();
        let dir = statedir::StateDir::open(tmp.path()).unwrap();
        let s = Sections::open(dir, sections::Visibility::Users, &["pro", "amateur"]).unwrap();
        s.set("pro", pro).unwrap();
        (tmp, s)
    }

    #[test]
    fn only_admins_edit_and_manage_tasks() {
        let (_tmp, s) = sections(sections::Visibility::Users);
        let on = Policy { editing: true };
        let off = Policy { editing: false };
        let admin = Principal::new(crate::testutil::member(true), Arc::clone(&s));
        let user = Principal::new(crate::testutil::member(false), Arc::clone(&s));
        let stranger = Principal::new(Identity::Stranger, s);
        assert!(admin.can_edit(&on, "pro/x.mp4") && admin.can_manage_tasks());
        assert!(!admin.can_edit(&off, "pro/x.mp4"));
        assert!(!user.can_edit(&on, "pro/x.mp4") && !user.can_manage_tasks());
        assert!(user.can_view("pro/x.mp4"));
        assert!(!stranger.can_view("pro/x.mp4") && !stranger.can_manage_tasks());
    }

    #[test]
    fn hidden_sections_are_hidden_from_paths_however_spelled() {
        let (_tmp, s) = sections(sections::Visibility::Admins);
        let user = crate::testutil::member(false);
        let admin = crate::testutil::member(true);
        for rel in [
            "pro/S/a.mp4",
            "pr%6f/S/a.mp4",
            "%70ro/x",
            "//pro/x",
            "pro",
            "",
            "..%2fpro",
            "%2e%2e/pro/x",
            "%ff/x",
        ] {
            assert!(!section_visible(&s, &user, rel), "{rel}");
        }
        assert!(section_visible(&s, &user, "amateur/P/b.jpg"));
        assert!(section_visible(&s, &admin, "pr%6f/S/a.mp4"));
        assert_eq!(library_path("/pro/S"), Some("/pro/S"));
        assert_eq!(library_path("/file/pro/S/a.mp4"), Some("pro/S/a.mp4"));
        assert_eq!(
            library_path("/api/cover-generate/still/pro/a.mp4"),
            Some("pro/a.mp4")
        );
        assert_eq!(library_path("/search"), None);
        assert_eq!(library_path("/"), None);
        assert_eq!(library_path("/api/status"), None);
    }

    #[test]
    fn auth_forms_and_stranger_paths() {
        for p in [
            "/login",
            "/logout",
            "/account",
            "/account/password",
            "/admin/users",
            "/admin/users/x/role",
            "/setup/abc",
        ] {
            assert!(auth_form(p), "{p}");
        }
        for p in ["/api/meta/x", "/administrator", "/loginx", "/"] {
            assert!(!auth_form(p), "{p}");
        }
        let may = |p: &str| stranger_may(&Request::get(p).body(axum::body::Body::empty()).unwrap());
        for p in ["/login", "/setup/x", "/static/style.css"] {
            assert!(may(p), "{p}");
        }
        for p in [
            "/",
            "/pro",
            "/file/pro/a.mp4",
            "/thumb/x",
            "/api/status",
            "/account",
            "/admin/users",
            "/search",
        ] {
            assert!(!may(p), "{p}");
        }
    }

    #[test]
    fn only_the_csrf_header_and_a_same_host_origin_pass() {
        let csrf = (CSRF_HEADER, "1");
        for (origin, host) in [
            ("https://localhost:3000", "localhost:3000"),
            ("http://VAULT.example", "vault.example"),
        ] {
            assert!(
                same_origin_request(&headers(&[csrf, ("origin", origin), ("host", host)])),
                "{origin}"
            );
        }
        for (origin, host) in [
            ("null", "localhost:3000"),
            ("http://localhost:3001", "localhost:3000"),
            ("http://localhost", "localhost:3000"),
            ("localhost:3000", "localhost:3000"),
            ("http://evil.example/localhost:3000", "localhost:3000"),
        ] {
            assert!(
                !same_origin_request(&headers(&[csrf, ("origin", origin), ("host", host)])),
                "{origin}"
            );
        }
        // An Origin but no Host can't be checked.
        assert!(!same_origin_request(&headers(&[
            csrf,
            ("origin", "http://localhost")
        ])));
        // The header's value doesn't matter, only that it is there.
        assert!(same_origin_request(&headers(&[(CSRF_HEADER, "")])));
    }
}
