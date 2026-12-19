//! Test-only: the one way PornVault's tests send a request through a
//! router and read the answer.
//!
//! ```ignore
//! let r = Req::get(router, "/whoami").cookie(&session).send().await;
//! assert_eq!(r.status, StatusCode::OK);
//! assert_eq!(r.body, "user admin=true");
//! ```
//!
//! Every request carries `Host: localhost` unless [`Req::header`] sets
//! another.

#![forbid(unsafe_code)]

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header},
};
use tower::ServiceExt as _;

/// A request being built.
#[must_use = "a request does nothing until it is sent"]
#[derive(Debug)]
pub struct Req {
    router: Router,
    req: Request<Body>,
}

impl Req {
    pub fn new(router: Router, method: Method, uri: &str) -> Req {
        let mut req = Request::new(Body::empty());
        *req.method_mut() = method;
        *req.uri_mut() = uri.parse().expect("a valid URI");
        req.headers_mut()
            .insert(header::HOST, HeaderValue::from_static("localhost"));
        Req { router, req }
    }

    pub fn get(router: Router, uri: &str) -> Req {
        Req::new(router, Method::GET, uri)
    }

    pub fn post(router: Router, uri: &str) -> Req {
        Req::new(router, Method::POST, uri)
    }

    /// Sets `name` (replacing any value it had).
    pub fn header(
        mut self,
        name: impl TryInto<HeaderName>,
        value: impl TryInto<HeaderValue>,
    ) -> Req {
        let name = name.try_into().ok().expect("a valid header name");
        let value = value.try_into().ok().expect("a valid header value");
        self.req.headers_mut().insert(name, value);
        self
    }

    /// Drops `name` (such as the default `Host`).
    pub fn without(mut self, name: impl axum::http::header::AsHeaderName) -> Req {
        self.req.headers_mut().remove(name);
        self
    }

    pub fn cookie(self, cookie: &str) -> Req {
        self.header(header::COOKIE, cookie)
    }

    /// Adds a request extension (an identity, a peer address), replacing
    /// one of the same type.
    pub fn extension<T: Clone + Send + Sync + 'static>(mut self, ext: T) -> Req {
        self.req.extensions_mut().insert(ext);
        self
    }

    /// A JSON body, with its content type.
    pub fn json(self, value: &serde_json::Value) -> Req {
        self.header(header::CONTENT_TYPE, "application/json")
            .body(value.to_string())
    }

    /// A form body (`a=1&b=2`), with its content type.
    pub fn form(self, form: &str) -> Req {
        self.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form.to_owned())
    }

    pub fn body(mut self, body: impl Into<Body>) -> Req {
        *self.req.body_mut() = body.into();
        self
    }

    pub async fn send(self) -> Resp {
        let resp = self.router.oneshot(self.req).await.expect("infallible");
        let (parts, body) = resp.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX)
            .await
            .expect("the body can be read")
            .to_vec();
        Resp {
            status: parts.status,
            content_type: header_str(&parts.headers, header::CONTENT_TYPE),
            location: header_str(&parts.headers, header::LOCATION),
            body: String::from_utf8_lossy(&bytes).into_owned(),
            json: serde_json::from_slice(&bytes).unwrap_or_default(),
            headers: parts.headers,
            bytes,
        }
    }
}

/// An answer, read whole, in every form a test may want.
#[derive(Debug)]
#[non_exhaustive]
pub struct Resp {
    pub status: StatusCode,
    pub headers: HeaderMap,
    /// `Content-Type`.
    pub content_type: Option<String>,
    /// `Location`.
    pub location: Option<String>,
    pub bytes: Vec<u8>,
    /// The body as text (lossy).
    pub body: String,
    /// The body as JSON; `null` if it isn't.
    pub json: serde_json::Value,
}

impl Resp {
    /// The value of the first `name` header, as text.
    pub fn header(&self, name: impl axum::http::header::AsHeaderName) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    /// The first `Set-Cookie` line for `name`, attributes and all.
    pub fn set_cookie(&self, name: &str) -> Option<&str> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| {
                v.strip_prefix(name)
                    .is_some_and(|rest| rest.starts_with('='))
            })
    }

    /// `name=value` of that cookie, ready to send back.
    pub fn cookie(&self, name: &str) -> Option<String> {
        let line = self.set_cookie(name)?;
        Some(line.split(';').next().unwrap_or(line).to_owned())
    }
}

fn header_str(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use axum::routing::{get, post};

    use super::*;

    fn router() -> Router {
        Router::new()
            .route(
                "/echo",
                post(|headers: HeaderMap, body: String| async move {
                    let ctype = headers[header::CONTENT_TYPE].to_str().unwrap().to_owned();
                    (
                        [(header::SET_COOKIE, "s=1; Path=/")],
                        format!("{ctype} {body}"),
                    )
                }),
            )
            .route(
                "/host",
                get(|headers: HeaderMap| async move {
                    headers[header::HOST].to_str().unwrap().to_owned()
                }),
            )
    }

    #[tokio::test]
    async fn sends_and_reads_back() {
        let r = Req::post(router(), "/echo").form("a=1").send().await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(r.body, "application/x-www-form-urlencoded a=1");
        assert_eq!(r.cookie("s").as_deref(), Some("s=1"));
        assert_eq!(r.cookie("x"), None);
        let r = Req::get(router(), "/host").send().await;
        assert_eq!(r.body, "localhost");
        let r = Req::get(router(), "/host")
            .header(header::HOST, "vault.example")
            .send()
            .await;
        assert_eq!(r.body, "vault.example");
        assert_eq!(
            Req::get(router(), "/nope").send().await.status,
            StatusCode::NOT_FOUND
        );
    }
}
