//! Status panel API, in the admin API group (see `http::access`).
//!
//! ```text
//! GET  /api/status            -> Snapshot (JSON)
//! GET  /api/status/events     -> text/event-stream, one Snapshot per change
//! POST /api/tasks/{id}/run    -> 202 Snapshot | 404 | 409 { "error": "already running" }
//! ```
//!
//! Anyone but an admin gets 404 from every route, so they can't tell the
//! routes exist.

use std::{convert::Infallible, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use serde_json::json;

use crate::http::access::Routes;

use super::{TaskRegistry, registry::TriggerError};

const KEEP_ALIVE: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct TasksState {
    pub registry: Arc<TaskRegistry>,
}

pub fn routes(state: TasksState) -> Routes {
    Routes {
        admin_api: Router::new()
            .route("/api/status", get(status))
            .route("/api/status/events", get(events))
            .route("/api/tasks/{id}/run", post(run))
            .with_state(state),
        ..Routes::default()
    }
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response()
}

fn no_store(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn status(State(state): State<TasksState>) -> Response {
    no_store(Json(state.registry.snapshot()).into_response())
}

async fn events(State(state): State<TasksState>) -> Response {
    let rx = state.registry.subscribe();
    tracing::debug!(
        listeners = state.registry.listeners(),
        "status panel connected"
    );
    let stream = futures_util::stream::unfold((rx, Listener), |(mut rx, l)| async move {
        // Ends the stream when the registry goes away (shutdown).
        rx.changed().await.ok()?;
        let snapshot = Arc::clone(&rx.borrow_and_update());
        let event = Event::default()
            .json_data(&*snapshot)
            .unwrap_or_else(|_| Event::default().comment("unserializable status"));
        Some((Ok::<_, Infallible>(event), (rx, l)))
    });
    no_store(
        Sse::new(stream)
            .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
            .into_response(),
    )
}

/// Lives as long as one status panel's event stream.
struct Listener;

impl Drop for Listener {
    fn drop(&mut self) {
        tracing::debug!("status panel disconnected");
    }
}

async fn run(State(state): State<TasksState>, Path(id): Path<String>) -> Response {
    match state.registry.trigger(&id) {
        Ok(()) => no_store((StatusCode::ACCEPTED, Json(state.registry.snapshot())).into_response()),
        Err(TriggerError::NotTriggerable) => not_found(),
        Err(TriggerError::AlreadyRunning) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "already running" })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Method, Request},
    };
    use futures_util::StreamExt;
    use tower::ServiceExt;
    use vaulttest::{Req, Resp};

    use super::*;
    use crate::tasks::{TaskStatus, registry::tests::registry};

    /// The status API as an admin (`true`) or as a user who isn't one.
    fn app(admin: bool) -> (Router, Arc<TaskRegistry>, tempfile::TempDir) {
        let (reg, _, _) = registry();
        let reg = Arc::new(reg);
        let routes = super::routes(TasksState {
            registry: Arc::clone(&reg),
        });
        let (router, dir) = crate::testutil::guarded(
            routes,
            if admin {
                vaultauth::fixtures::admin()
            } else {
                vaultauth::fixtures::user(1)
            },
        );
        (router, reg, dir)
    }

    fn req(app: &Router, method: Method, uri: &str) -> Req {
        Req::new(app.clone(), method, uri)
    }

    #[tokio::test]
    async fn everything_is_hidden_when_denied() {
        let (app, reg, _dir) = app(false);
        for (method, uri) in [
            (Method::GET, "/api/status"),
            (Method::GET, "/api/status/events"),
            (Method::POST, "/api/tasks/trig/run"),
        ] {
            let Resp { status, .. } = req(&app, method.clone(), uri).send().await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
        }
        assert!(!reg.snapshot().busy, "nothing was triggered");
    }

    #[tokio::test]
    async fn status_returns_the_snapshot() {
        let (app, _, _dir) = app(true);
        let Resp {
            status,
            headers,
            json: body,
            ..
        } = req(&app, Method::GET, "/api/status").send().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(body["busy"], false);
        assert_eq!(body["tasks"][1]["id"], "trig");
        assert_eq!(body["tasks"][1]["triggerable"], true);
    }

    #[tokio::test]
    async fn run_starts_once_and_rejects_the_rest() {
        let (app, _, _dir) = app(true);
        let Resp {
            status, json: body, ..
        } = req(&app, Method::POST, "/api/tasks/trig/run").send().await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["busy"], true);
        assert_eq!(body["tasks"][1]["state"], "running");

        let Resp {
            status, json: body, ..
        } = req(&app, Method::POST, "/api/tasks/trig/run").send().await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"], "already running");

        for id in ["plain", "missing"] {
            let uri = format!("/api/tasks/{id}/run");
            let Resp { status, .. } = req(&app, Method::POST, &uri).send().await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{id}");
        }
        let Resp { status, .. } = req(&app, Method::GET, "/api/tasks/trig/run").send().await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    }

    async fn next_event(body: &mut axum::body::BodyDataStream) -> serde_json::Value {
        let mut buf = String::new();
        loop {
            let chunk = tokio::time::timeout(Duration::from_secs(5), body.next())
                .await
                .expect("an event arrives")
                .expect("stream still open")
                .unwrap();
            buf.push_str(std::str::from_utf8(&chunk).unwrap());
            if let Some(frame) = buf.strip_suffix("\n\n") {
                let data = frame
                    .lines()
                    .find_map(|l| l.strip_prefix("data: "))
                    .expect("a data line");
                return serde_json::from_str(data).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn events_stream_the_current_state_then_changes() {
        let (app, reg, _dir) = app(true);
        let resp = app
            .oneshot(
                Request::get("/api/status/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "text/event-stream");
        let mut body = resp.into_body().into_data_stream();

        let first = next_event(&mut body).await;
        assert_eq!(first["busy"], false);

        reg.trigger("trig").unwrap();
        let second = next_event(&mut body).await;
        assert_eq!(second["busy"], true);
        assert!(reg.snapshot().tasks[1].state != TaskStatus::Idle.into());
    }
}
