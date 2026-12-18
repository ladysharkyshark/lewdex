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
use vaultauth::{Identity, Users};

use crate::views::{self, Viewer};

/// The identity of a request, and what it may do.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Principal(Identity);

impl Principal {
    pub fn new(identity: Identity) -> Principal {
        Principal(identity)
    }

    /// May this principal see `rel` (a library path) and its metadata?
    pub fn can_view(&self, _rel: &str) -> bool {
        !self.0.is_stranger()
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
}

/// Paths of `vaultauth`'s forms, which check `Origin` themselves.
fn auth_form(path: &str) -> bool {
    matches!(path, "/login" | "/logout" | "/account" | "/admin/users")
        || ["/setup/", "/account/", "/admin/users/"]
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
    let viewer = Viewer {
        user: identity.is_user(),
        name: identity
            .user_id()
            .and_then(|id| g.users.get(id))
            .map(|a| a.username),
        admin: identity.is_admin(),
        guest: matches!(identity, Identity::Guest { .. }),
    };
    req.extensions_mut().insert(Principal::new(identity));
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

    #[test]
    fn only_admins_edit_and_manage_tasks() {
        let on = Policy { editing: true };
        let off = Policy { editing: false };
        let admin = Principal::new(Identity::User {
            id: "0".repeat(32).parse().unwrap(),
            admin: true,
        });
        let user = Principal::new(Identity::User {
            id: "1".repeat(32).parse().unwrap(),
            admin: false,
        });
        let stranger = Principal::default();
        assert!(admin.can_edit(&on, "pro/x.mp4") && admin.can_manage_tasks());
        assert!(!admin.can_edit(&off, "pro/x.mp4"));
        assert!(!user.can_edit(&on, "pro/x.mp4") && !user.can_manage_tasks());
        assert!(user.can_view("pro/x.mp4"));
        assert!(!stranger.can_view("pro/x.mp4") && !stranger.can_manage_tasks());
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
