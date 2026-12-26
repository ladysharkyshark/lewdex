//! Middleware for the whole router.
//!
//! [`host_guard`] defends against DNS rebinding. A hostile web page can point
//! its own domain at `127.0.0.1` (or any LAN address) after loading, and from
//! then on its scripts talk to this server *same-origin*: no CORS, and the
//! `Origin == Host` check of the CSRF layer passes because the attacker owns
//! both names. The one thing such a request cannot fake is the `Host` header:
//! it is the attacker's domain. So only these hosts are accepted:
//!
//! * IP literals (`127.0.0.1:3000`, `[::1]`, `192.168.1.5`): a rebinding
//!   attack needs a DNS name, by definition;
//! * `localhost` and `*.localhost`, which browsers resolve to loopback
//!   themselves (RFC 6761) and never ask DNS for;
//! * the names in `ALLOWED_HOSTS` (comma-separated, ports ignored), for
//!   serving under a real hostname.
//!
//! A request without a `Host` (HTTP/1.0 scripts) is let through: browsers
//! always send one.

use axum::{
    extract::{Request, State},
    http::{HeaderName, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use parking_lot::Mutex;
use std::{collections::HashSet, net::IpAddr, sync::Arc, time::Duration};
use tower_http::cors::{AllowOrigin, CorsLayer};

/// Hostnames accepted on top of IP literals and `localhost`.
#[derive(Clone, Debug, Default)]
pub struct AllowedHosts(Arc<[String]>, Arc<Warned>);

/// Hosts already warned about: one `warn` per host name, then `debug`, so a
/// scanner can't flood the log.
#[derive(Debug, Default)]
struct Warned(Mutex<HashSet<String>>);

/// Most distinct refused hosts remembered; past that, every refusal logs at
/// `debug`.
const WARN_HOSTS: usize = 256;

impl Warned {
    /// True the first time `host` is refused.
    fn first(&self, host: &str) -> bool {
        let mut seen = self.0.lock();
        seen.len() < WARN_HOSTS && seen.insert(host.to_owned())
    }
}

/// Lets a web app on any other origin use the API with an app token. Only a
/// request with an `Authorization` header (or the preflight asking to send
/// one) is answered with CORS headers, and never `Allow-Credentials`: what a
/// browser gets with its cookies stays unreadable to other origins, also
/// from its cache.
pub fn cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|_, req| {
            req.method == Method::OPTIONS || req.headers.contains_key(header::AUTHORIZATION)
        }))
        .allow_methods([Method::GET, Method::POST, Method::PUT])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, header::RANGE])
        .expose_headers([header::CONTENT_RANGE, header::ACCEPT_RANGES])
        .max_age(Duration::from_secs(2 * 60 * 60))
        .vary([header::ORIGIN])
}

impl AllowedHosts {
    /// Parses `ALLOWED_HOSTS`: comma-separated names, case-insensitive, a
    /// trailing dot or a `:port` is ignored.
    pub fn parse(list: &str) -> AllowedHosts {
        AllowedHosts(
            list.split(',')
                .map(|h| normalize(strip_port(h.trim())))
                .filter(|h| !h.is_empty())
                .collect(),
            Arc::default(),
        )
    }

    /// Is a request with this `Host` header value (port included) acceptable?
    pub fn permits(&self, host: &str) -> bool {
        let name = strip_port(host);
        if name.starts_with('[') {
            // IPv6 literals are the only bracketed form.
            return name
                .strip_prefix('[')
                .and_then(|n| n.strip_suffix(']'))
                .is_some_and(|ip| ip.parse::<std::net::Ipv6Addr>().is_ok());
        }
        if name.parse::<IpAddr>().is_ok() {
            return true;
        }
        let name = normalize(name);
        name == "localhost" || name.ends_with(".localhost") || self.0.contains(&name)
    }
}

/// `example.com:3000` -> `example.com`, `[::1]:3000` -> `[::1]`.
fn strip_port(host: &str) -> &str {
    if let Some(end) = host.find(']') {
        return &host[..=end];
    }
    host.rsplit_once(':').map_or(host, |(name, _)| name)
}

fn normalize(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

pub async fn host_guard(State(allowed): State<AllowedHosts>, req: Request, next: Next) -> Response {
    // HTTP/2 carries the host in the URI's authority instead of a header.
    let host = match req.headers().get(header::HOST) {
        Some(v) => v.to_str().ok().map(str::to_owned),
        None => req.uri().authority().map(|a| a.as_str().to_owned()),
    };
    match host {
        None if !req.headers().contains_key(header::HOST) => next.run(req).await,
        Some(h) if allowed.permits(&h) => next.run(req).await,
        h => {
            if allowed.1.first(h.as_deref().unwrap_or("")) {
                tracing::warn!(host = ?h, "refused request for an unknown host name; add it to ALLOWED_HOSTS if it is yours (further refusals for it log at debug)");
            } else {
                tracing::debug!(host = ?h, "refused request for an unknown host name");
            }
            (
                StatusCode::MISDIRECTED_REQUEST,
                "unknown host name: add it to ALLOWED_HOSTS",
            )
                .into_response()
        }
    }
}

/// Every script, stylesheet and image this app uses is its own file, so the
/// browser is told to run and load nothing else: a value from a file's
/// metadata that ever slipped past escaping still couldn't run a script.
/// `data:` and `blob:` images are what the preview canvas and the cover
/// editor make locally; scripts may still set styles through the DOM. Other
/// sites embedding thumbnails and media (hotlinking) is unaffected: this
/// governs what these pages load, not who loads these files.
pub const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; font-src 'self'; \
object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

/// Headers every response gets:
///
/// * `X-Content-Type-Options: nosniff`: the browser must believe the
///   `Content-Type` we send and never guess a script or stylesheet out of
///   something else;
/// * `Content-Security-Policy` ([`CSP`]): only this app's own scripts,
///   styles and images, and no other site may show these pages in a frame,
///   which rules out clickjacking the editor;
/// * `X-Robots-Tag` ([`ROBOTS_TAG`]): search engines must not index, follow
///   or archive anything here, media and images included (which
///   `robots.txt` alone can't promise: a URL linked from elsewhere may be
///   indexed without being crawled).
pub const RESPONSE_HEADERS: [(HeaderName, HeaderValue); 3] = [
    (
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    ),
    (
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    ),
    (
        HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static(ROBOTS_TAG),
    ),
];

/// `X-Robots-Tag` on every response.
pub const ROBOTS_TAG: &str = "noindex, nofollow, noarchive";

/// `/robots.txt`: no crawling anywhere.
pub const ROBOTS_TXT: &str = "User-agent: *\nDisallow: /\n";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_literals_and_localhost_are_always_allowed() {
        let a = AllowedHosts::default();
        for h in [
            "127.0.0.1",
            "127.0.0.1:3000",
            "192.168.1.20:80",
            "[::1]",
            "[::1]:3000",
            "localhost:3000",
            "LOCALHOST",
            "app.localhost:3000",
        ] {
            assert!(a.permits(h), "{h}");
        }
    }

    #[test]
    fn each_refused_host_is_warned_about_once() {
        let w = Warned::default();
        assert!(w.first("evil.example"));
        assert!(!w.first("evil.example"));
        assert!(w.first("other.example"));
        // A flood of distinct names stops warning past the cap.
        for i in 0..WARN_HOSTS {
            w.first(&format!("h{i}.example"));
        }
        assert!(!w.first("late.example"));
    }

    #[test]
    fn other_names_need_the_allowlist() {
        let a = AllowedHosts::default();
        for h in [
            "evil.example:3000",
            "localhost.evil.example",
            "127.0.0.1.nip.io",
            "[evil]",
            "",
        ] {
            assert!(!a.permits(h), "{h}");
        }
        let a = AllowedHosts::parse(" Vault.Home.Arpa. , nas:8080,");
        assert!(a.permits("vault.home.arpa:3000"));
        assert!(a.permits("vault.home.arpa."));
        assert!(a.permits("NAS"));
        assert!(!a.permits("evil.example"));
    }
}
