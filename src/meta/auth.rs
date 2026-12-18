//! The seam where real authentication plugs in later.
//!
//! There is no login yet. What exists is the *shape* of it:
//!
//! * every `/api` request passes through [`guard`], which attaches a [`Principal`];
//! * handlers never decide on their own: they ask the principal (`can_view`,
//!   `can_edit`), so per-user or per-folder rules need no handler changes;
//! * mutating requests must carry `X-PornVault-Request` (a header a cross-site form
//!   cannot send, and one that forces a CORS preflight for cross-site scripts) and,
//!   if the browser sent `Origin`, it must match `Host`. That is the CSRF defence a
//!   cookie-based session will also need.
//!
//! To add auth: make `guard` look up a session / token, return 401 when missing,
//! and put a real `Principal::User { .. }` in the request extensions.

use axum::{
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Principal {
    /// Nobody is logged in (the only kind that exists today).
    Anonymous,
}

impl Principal {
    /// May this principal see metadata for `rel`?
    pub fn can_view(&self, _rel: &str) -> bool {
        true
    }

    /// May this principal modify metadata for `rel`? Today: only when editing is enabled.
    pub fn can_edit(&self, policy: &Policy, _rel: &str) -> bool {
        policy.editing
    }

    /// May this principal see background tasks and start them? Same rule as
    /// editing until there are users.
    pub fn can_manage_tasks(&self, policy: &Policy) -> bool {
        policy.editing
    }
}

/// Deployment-level switches.
#[derive(Clone, Debug)]
pub struct Policy {
    /// Whether metadata edits are accepted at all.
    pub editing: bool,
}

impl Policy {
    /// `EDITING=on|off|auto`. `auto` (the default) enables editing only when the server
    /// listens on a loopback address, because there is no authentication yet.
    pub fn from_env(bind: &str) -> Policy {
        Policy::from_setting(std::env::var("EDITING").ok().as_deref(), bind)
    }

    /// [`Policy::from_env`] for a given `EDITING` value (`None` when unset).
    pub fn from_setting(setting: Option<&str>, bind: &str) -> Policy {
        let var = setting.unwrap_or("auto");
        let loopback = bind
            .parse::<std::net::SocketAddr>()
            .map(|a| a.ip().is_loopback())
            .unwrap_or(false);
        let editing = match var.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => loopback,
        };
        if editing && !loopback {
            tracing::warn!(
                "metadata editing is ON for a non-loopback address and there is no authentication"
            );
        }
        Policy { editing }
    }
}

pub const CSRF_HEADER: &str = "x-pornvault-request";

/// Middleware for the whole `/api` tree.
pub async fn guard(State(_policy): State<Policy>, mut req: Request, next: Next) -> Response {
    let mutating = !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if mutating && !same_origin_request(req.headers()) {
        tracing::warn!(
            method = %req.method(),
            path = %req.uri().path(),
            origin = ?req.headers().get(header::ORIGIN),
            has_header = req.headers().contains_key(CSRF_HEADER),
            "refused a cross-site or malformed request"
        );
        return (StatusCode::FORBIDDEN, "cross-site or malformed request").into_response();
    }
    req.extensions_mut().insert(Principal::Anonymous);
    next.run(req).await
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
    fn editing_defaults_to_loopback_only() {
        let editing = |setting, bind| Policy::from_setting(setting, bind).editing;
        for bind in ["127.0.0.1:3000", "[::1]:3000", "127.8.9.1:80"] {
            assert!(editing(None, bind), "{bind}");
            assert!(editing(Some("auto"), bind), "{bind}");
        }
        for bind in [
            "0.0.0.0:3000",
            "192.168.1.5:3000",
            "[::]:3000",
            "localhost:3000",
            "junk",
        ] {
            assert!(!editing(None, bind), "{bind}: not a loopback address");
            assert!(!editing(Some("whatever"), bind), "{bind}");
        }
        for on in ["1", "true", "YES", " on "] {
            assert!(editing(Some(on), "0.0.0.0:3000"), "{on}");
        }
        for off in ["0", "false", "No", "OFF "] {
            assert!(!editing(Some(off), "127.0.0.1:3000"), "{off}");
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
