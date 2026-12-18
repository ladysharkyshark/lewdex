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
use vaultauth::{Identity, MediaLinks, UserId, Users};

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
    /// For the name in the page header, and whether a signed link's user
    /// still exists and what they may see.
    pub users: Users,
    /// Checks signed media links.
    pub links: MediaLinks,
}

/// Paths of `vaultauth`'s forms, which check `Origin` themselves.
fn auth_form(path: &str) -> bool {
    matches!(
        path,
        "/login" | "/logout" | "/account" | "/admin/users" | "/admin/passes"
    ) || ["/setup/", "/account/", "/admin/users/", "/admin/passes/"]
        .iter()
        .any(|p| path.starts_with(p))
}

/// What a request with no login and no guest pass may still reach: the
/// login, setup and guest pass pages, the stylesheet and scripts they use,
/// and `robots.txt`. (A signed media link is checked separately, see
/// [`signed_media`].)
pub fn stranger_may(req: &Request) -> bool {
    let path = req.uri().path();
    matches!(path, "/login" | "/logout" | "/robots.txt")
        || path.starts_with("/setup/")
        || path.starts_with("/pass/")
        || path.starts_with("/static/")
}

/// Routes a signed media link opens: the file itself, its thumbnail and its
/// animated preview. Never `/download`, `/view` or the API.
const SIGNED_ROUTES: [&str; 3] = ["/file/", "/thumb/", "/preview/"];

/// Routes that serve media: they need a guest or a user (or a signed link).
/// `/download` needs a user.
pub const DOWNLOAD: &str = "/download/";

/// The library path a request for one of [`SIGNED_ROUTES`] asks for,
/// percent-decoded the way the router's `Path` extractor decodes it.
fn signed_route_rel(path: &str) -> Option<String> {
    let rest = SIGNED_ROUTES
        .iter()
        .find_map(|prefix| path.strip_prefix(prefix))?;
    percent_encoding::percent_decode_str(rest)
        .decode_utf8()
        .ok()
        .map(|rel| rel.into_owned())
}

/// The identity a signed media link stands in for, if `req` is a read of
/// one of [`SIGNED_ROUTES`] carrying a genuine, unexpired link whose user
/// still exists and may still see the file. Section visibility is that
/// user's: a link never shows more than its user could see.
fn signed_media(g: &Guard, req: &Request) -> Option<Identity> {
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        return None;
    }
    let query = req.uri().query()?;
    let rel = signed_route_rel(req.uri().path())?;
    let user: UserId = g.links.verify(&rel, query)?;
    let account = g.users.get(&user)?;
    let minter = Identity::User {
        admin: account.is_admin(),
        id: user,
    };
    Principal::new(minter.clone())
        .can_view(rel.trim_matches('/'))
        .then_some(minter)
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
    if identity.is_stranger()
        && !stranger_may(&req)
        && let Some(minter) = signed_media(&g, &req)
    {
        // The request is answered for the link's user, so the handlers'
        // visibility checks are theirs; the `Identity` extension stays
        // `Stranger`, so anything that limits strangers still does.
        req.extensions_mut().insert(Principal::new(minter));
        return views::VIEWER.scope(Viewer::default(), next.run(req)).await;
    }
    if path.starts_with(DOWNLOAD) && !identity.is_user() && !identity.is_stranger() {
        // Guests browse and stream; downloading is for accounts.
        return (StatusCode::FORBIDDEN, "downloads need an account").into_response();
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
            "/admin/passes",
            "/admin/passes/x/revoke",
            "/setup/abc",
        ] {
            assert!(auth_form(p), "{p}");
        }
        for p in ["/api/meta/x", "/administrator", "/loginx", "/"] {
            assert!(!auth_form(p), "{p}");
        }
        let may = |p: &str| stranger_may(&Request::get(p).body(axum::body::Body::empty()).unwrap());
        for p in [
            "/login",
            "/setup/x",
            "/static/style.css",
            "/pass/id/secret",
            "/robots.txt",
        ] {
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
            "/admin/passes",
            "/search",
            "/passes",
            "/download/pro/a.mp4",
        ] {
            assert!(!may(p), "{p}");
        }
    }

    #[test]
    fn signed_links_open_only_file_thumb_and_preview() {
        assert_eq!(
            signed_route_rel("/file/pro/a%20b%2B.mp4").as_deref(),
            Some("pro/a b+.mp4")
        );
        assert_eq!(signed_route_rel("/thumb/x").as_deref(), Some("x"));
        assert_eq!(signed_route_rel("/preview/x").as_deref(), Some("x"));
        for p in [
            "/download/x",
            "/view/x",
            "/cover/x",
            "/api/meta/x",
            "/file",
            "/files/x",
            "/file/%FF",
        ] {
            assert_eq!(signed_route_rel(p), None, "{p}");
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
