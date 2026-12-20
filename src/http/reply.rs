//! How handlers fail, and the helpers they share: the off-thread runner and
//! the `If-None-Match` check.
//!
//! A handler returns `Result<_, AppError>`. The error answers as JSON,
//! `{ "error": "message", "field": "date" | null }`, with its status; the
//! page groups turn it into an HTML page ([`html_errors`], a layer in
//! `access::Routes::build`), so each route group has one error shape.
//! Server errors are logged once, here.

use std::borrow::Cow;

use axum::{
    Json,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Serialize;
use tower_http::set_header::SetResponseHeaderLayer;

use crate::{meta::model::Field, views};

/// A failed request: its status, a message for the person asking, and the
/// form field it is about, if any.
#[derive(Clone, Debug)]
pub struct AppError {
    status: StatusCode,
    message: Cow<'static, str>,
    field: Option<Field>,
}

impl AppError {
    pub fn new(status: StatusCode, message: impl Into<Cow<'static, str>>) -> AppError {
        AppError {
            status,
            message: message.into(),
            field: None,
        }
    }

    /// 404. Also what anything hidden from the principal answers.
    pub fn not_found() -> AppError {
        AppError::new(StatusCode::NOT_FOUND, "not found")
    }

    pub fn bad_request(message: impl Into<Cow<'static, str>>) -> AppError {
        AppError::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn forbidden(message: impl Into<Cow<'static, str>>) -> AppError {
        AppError::new(StatusCode::FORBIDDEN, message)
    }

    /// 503: busy, or not ready yet; worth trying again.
    pub fn unavailable(message: impl Into<Cow<'static, str>>) -> AppError {
        AppError::new(StatusCode::SERVICE_UNAVAILABLE, message)
    }

    /// 500. `error` is logged, never shown.
    pub fn internal(error: impl std::fmt::Display) -> AppError {
        tracing::error!(%error, "request failed");
        AppError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "something went wrong; try again",
        )
    }

    /// The same error, about one form field.
    pub fn on(mut self, field: Field) -> AppError {
        self.field = Some(field);
        self
    }
}

impl From<std::io::Error> for AppError {
    fn from(error: std::io::Error) -> AppError {
        AppError::internal(error)
    }
}

#[derive(Serialize)]
struct Body<'a> {
    error: &'a str,
    field: Option<Field>,
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let mut resp = (
            self.status,
            Json(Body {
                error: &self.message,
                field: self.field,
            }),
        )
            .into_response();
        resp.extensions_mut().insert(self);
        resp
    }
}

/// For the page groups: an [`AppError`] answers as a page.
pub async fn html_errors(resp: Response) -> Response {
    let Some(error) = resp.extensions().get::<AppError>().cloned() else {
        return resp;
    };
    let page = if error.status == StatusCode::NOT_FOUND {
        views::not_found()
    } else {
        views::error_page(&error.message)
    };
    (error.status, page).into_response()
}

/// The layer for responses nothing may keep: admin pages, one user's own
/// lists.
pub fn no_store() -> SetResponseHeaderLayer<HeaderValue> {
    SetResponseHeaderLayer::overriding(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
}

/// Runs `f` on the blocking pool (directory walks, file reads, stores
/// that write). A panic in `f` (already logged by the panic hook) is a 500.
pub async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(AppError::internal)
}

/// Whether `req`'s `If-None-Match` names `etag` (a quoted tag), so the
/// answer is `304 Not Modified`. RFC 9110 §13.1.2: a weak comparison, over a
/// comma-separated list or `*`.
pub fn not_modified(etag: &HeaderValue, req: &HeaderMap) -> bool {
    req.get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.trim_start_matches("W/").as_bytes() == etag.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn errors_are_json_until_a_page_group_makes_them_pages() {
        let resp = AppError::bad_request("no").on(Field::Date).into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let page = html_errors(resp).await;
        assert_eq!(page.status(), StatusCode::BAD_REQUEST);
        let ctype = page.headers()[axum::http::header::CONTENT_TYPE].clone();
        assert!(
            ctype.to_str().unwrap().starts_with("text/html"),
            "{ctype:?}"
        );

        let json = AppError::bad_request("no").on(Field::Date).into_response();
        let body = axum::body::to_bytes(json.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], br#"{"error":"no","field":"date"}"#);

        let ok = html_errors(StatusCode::NO_CONTENT.into_response()).await;
        assert_eq!(ok.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn a_panic_off_thread_is_a_500() {
        let failed = blocking(|| panic!("probe")).await.unwrap_err();
        assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(blocking(|| 2).await.unwrap(), 2);
    }
}
