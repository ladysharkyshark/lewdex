//! JSON API. All of it sits behind `auth::guard`.
//!
//! ```text
//! GET    /api/meta/{path}          -> { snapshot, etag, editable }
//! PUT    /api/meta/{path}          <- { expected_etag?, metadata, cover? }   -> { snapshot, etag, editable }
//!                                     cover: {"action":"keep"} | {"action":"remove"} | {"action":"set","token":"..."}
//! POST   /api/cover-stage          <- raw image bytes (up to 128 MiB)  -> { token, cover, preview_url }
//! POST   /api/cover-generate/{still|animated}/{path}                  -> { token, cover, preview_url }
//!                                     stages a WebP made from the video itself (see below)
//! GET    /api/cover-stage/{token}  -> the staged (already transcoded) image
//! GET    /cover/{path}             -> the stored cover (ETag, 304 aware)
//! ```
//!
//! Errors are `{ "error": "message", "field": "date" | null }` with a matching status:
//! 400 invalid input, 403 not allowed, 404, 409 file changed, 415 unsupported type,
//! 422 unreadable file, 500, 503 metadata not read yet (the background pass
//! hasn't reached the file; nothing is read on demand).
//!
//! `cover-generate` stages, like an upload, the thumbnail the app generates
//! for a video, built from the video's own frames (any stored or embedded
//! cover is ignored): `still`, the middle frame as a WebP, or `animated`, the
//! animated WebP grid preview. Saving it with `{"action":"set"}` embeds it.
//! Videos only; photos get 415.
//!
//! Mutating requests need the `X-PornVault-Request: 1` header (see `auth`).

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};

use crate::{
    library::{Kind, Library},
    thumbs::{Thumbs, Variant},
};

use super::{
    MetaError,
    auth::{self, Policy, Principal},
    cache::stamp_of,
    model::{CoverEdit, CoverInfo, Field, Metadata, Snapshot},
    store::{Lookup, MetaStore},
};

/// Largest accepted cover upload.
const MAX_COVER_BYTES: usize = 128 * 1024 * 1024;

#[derive(Clone)]
pub struct ApiState {
    pub lib: Arc<Library>,
    pub store: Arc<MetaStore>,
    pub policy: Policy,
    pub thumbs: Arc<Thumbs>,
}

pub fn router(state: ApiState) -> Router {
    let guarded = Router::new()
        .route("/api/meta/{*path}", get(get_meta).put(put_meta))
        .route(
            "/api/cover-stage",
            // Animated WebP covers outgrow axum's 2 MiB default; the cap keeps
            // a single upload from exhausting memory (it is buffered whole).
            post(stage_cover).layer(DefaultBodyLimit::max(MAX_COVER_BYTES)),
        )
        .route("/api/cover-stage/{token}", get(get_staged))
        .route(
            "/api/cover-generate/{variant}/{*path}",
            post(stage_generated),
        )
        .route("/cover/{*path}", get(get_cover))
        .layer(middleware::from_fn_with_state(
            state.policy.clone(),
            auth::guard,
        ));
    guarded.with_state(state)
}

// ------------------------------------------------------------------ errors

pub struct ApiError(MetaError, Option<Field>);

impl From<MetaError> for ApiError {
    fn from(e: MetaError) -> Self {
        ApiError(e, None)
    }
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    error: String,
    field: Option<&'a Field>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match &self.0 {
            MetaError::Invalid(_) => StatusCode::BAD_REQUEST,
            MetaError::NotFound => StatusCode::NOT_FOUND,
            MetaError::Forbidden => StatusCode::FORBIDDEN,
            MetaError::Conflict => StatusCode::CONFLICT,
            MetaError::Unsupported(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            MetaError::Parse(_) => StatusCode::UNPROCESSABLE_ENTITY,
            MetaError::NoSpace(_) => StatusCode::INSUFFICIENT_STORAGE,
            MetaError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
            MetaError::Pending => StatusCode::SERVICE_UNAVAILABLE,
        };
        if status.is_server_error() || status == StatusCode::UNPROCESSABLE_ENTITY {
            tracing::warn!(error = %self.0, "metadata request failed");
        }
        (
            status,
            Json(ErrorBody {
                error: self.0.to_string(),
                field: self.1.as_ref(),
            }),
        )
            .into_response()
    }
}

fn forbidden() -> ApiError {
    MetaError::Forbidden.into()
}

// ------------------------------------------------------------------ handlers

#[derive(Serialize)]
pub struct MetaResponse {
    pub snapshot: Arc<Snapshot>,
    pub etag: String,
    pub editable: bool,
}

async fn resolve(state: &ApiState, rel: &str) -> Result<std::path::PathBuf, MetaError> {
    resolve_kind(state, rel).await.map(|(p, _)| p)
}

async fn resolve_kind(
    state: &ApiState,
    rel: &str,
) -> Result<(std::path::PathBuf, Kind), MetaError> {
    let lib = Arc::clone(&state.lib);
    let rel = rel.to_owned();
    tokio::task::spawn_blocking(move || lib.media_file(&rel))
        .await
        .expect("blocking task panicked")
        .ok_or(MetaError::NotFound)
}

async fn get_meta(
    State(state): State<ApiState>,
    Extension(who): Extension<Principal>,
    Path(rel): Path<String>,
) -> Result<Json<MetaResponse>, ApiError> {
    if !who.can_view(&rel) {
        return Err(MetaError::NotFound.into());
    }
    let path = resolve(&state, &rel).await?;
    let current = tokio::task::spawn_blocking(move || stamp_of(&path))
        .await
        .expect("blocking task panicked")?;
    let (snapshot, etag) = match state.store.lookup(rel.trim_matches('/'), Some(current)) {
        Lookup::Ready(s, e) => (s, e),
        Lookup::Pending => return Err(MetaError::Pending.into()),
        Lookup::Unreadable(e) => return Err(MetaError::Parse(e.to_string()).into()),
        Lookup::Unsupported => {
            return Err(
                MetaError::Unsupported("no metadata support for this file type".into()).into(),
            );
        }
    };
    Ok(Json(MetaResponse {
        snapshot,
        etag,
        editable: who.can_edit(&state.policy, &rel),
    }))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum CoverAction {
    Keep,
    Remove,
    Set { token: String },
}

#[derive(Deserialize)]
struct EditRequest {
    expected_etag: Option<String>,
    metadata: Metadata,
    #[serde(default = "keep")]
    cover: CoverAction,
}

fn keep() -> CoverAction {
    CoverAction::Keep
}

async fn put_meta(
    State(state): State<ApiState>,
    Extension(who): Extension<Principal>,
    Path(rel): Path<String>,
    Json(req): Json<EditRequest>,
) -> Result<Json<MetaResponse>, ApiError> {
    if !who.can_edit(&state.policy, &rel) {
        return Err(forbidden());
    }
    let (path, kind) = resolve_kind(&state, &rel).await?;
    let metadata = req
        .metadata
        .sanitize()
        .map_err(|e| ApiError(MetaError::Invalid(e.message), Some(e.field)))?;
    let cover = match req.cover {
        CoverAction::Keep => CoverEdit::Keep,
        CoverAction::Remove => CoverEdit::Remove,
        CoverAction::Set { token } => {
            CoverEdit::Set(state.store.staged(&token).await.ok_or_else(|| {
                MetaError::Invalid("the uploaded cover expired; upload it again".into())
            })?)
        }
    };
    let same_cover = matches!(cover, CoverEdit::Keep);
    let edited = state
        .store
        .edit(
            rel.trim_matches('/'),
            &path,
            req.expected_etag.as_deref(),
            metadata,
            cover,
        )
        .await?;
    if kind == Kind::Video {
        // Only metadata changed, not the pictures: the thumbnails made before
        // still apply. (A photo's could not: its orientation is metadata.)
        let (thumbs, before, after) = (Arc::clone(&state.thumbs), edited.before, edited.after);
        if let Err(e) = tokio::task::spawn_blocking(move || {
            thumbs.carry_over(&path, before, after, same_cover);
        })
        .await
        {
            tracing::error!(error = %e, "carrying thumbnails over an edit failed");
        }
    }
    Ok(Json(MetaResponse {
        snapshot: edited.snapshot,
        etag: edited.etag,
        editable: true,
    }))
}

#[derive(Serialize)]
struct Staged {
    token: String,
    cover: CoverInfo,
    preview_url: String,
}

async fn stage_cover(
    State(state): State<ApiState>,
    Extension(who): Extension<Principal>,
    body: Bytes,
) -> Result<Json<Staged>, ApiError> {
    if !who.can_edit(&state.policy, "") {
        return Err(forbidden());
    }
    let (token, cover) = state.store.stage(body.into()).await?;
    Ok(Json(Staged {
        preview_url: format!("/api/cover-stage/{token}"),
        token,
        cover,
    }))
}

/// Which generated thumbnail `cover-generate` stages.
#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Generated {
    Still,
    Animated,
}

async fn stage_generated(
    State(state): State<ApiState>,
    Extension(who): Extension<Principal>,
    Path((which, rel)): Path<(Generated, String)>,
) -> Result<Json<Staged>, ApiError> {
    if !who.can_view(&rel) {
        return Err(MetaError::NotFound.into());
    }
    if !who.can_edit(&state.policy, &rel) {
        return Err(forbidden());
    }
    let (path, kind) = resolve_kind(&state, &rel).await?;
    if kind != Kind::Video {
        return Err(MetaError::Unsupported(
            "only videos have generated thumbnails to embed".into(),
        )
        .into());
    }
    let variant = match which {
        Generated::Still => Variant::Still,
        Generated::Animated => Variant::Animated,
    };
    let bytes = state
        .thumbs
        .generated(&path, variant)
        .await
        .ok_or_else(|| MetaError::Parse("could not generate a thumbnail from this video".into()))?;
    let (token, cover) = state.store.stage(bytes).await?;
    Ok(Json(Staged {
        preview_url: format!("/api/cover-stage/{token}"),
        token,
        cover,
    }))
}

async fn get_staged(
    State(state): State<ApiState>,
    Extension(who): Extension<Principal>,
    Path(token): Path<String>,
) -> Result<Response, ApiError> {
    if !who.can_edit(&state.policy, "") {
        return Err(forbidden());
    }
    let c = state
        .store
        .staged(&token)
        .await
        .ok_or(MetaError::NotFound)?;
    Ok(image_response(c.mime, c.bytes, None, &HeaderMap::new()))
}

async fn get_cover(
    State(state): State<ApiState>,
    Extension(who): Extension<Principal>,
    Path(rel): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if !who.can_view(&rel) {
        return Err(MetaError::NotFound.into());
    }
    let path = resolve(&state, &rel).await?;
    let (cover, etag) = state
        .store
        .cover(rel.trim_matches('/'), &path)
        .await?
        .ok_or(MetaError::NotFound)?;
    Ok(image_response(
        cover.mime,
        cover.bytes,
        Some(etag),
        &headers,
    ))
}

fn image_response(mime: String, bytes: Vec<u8>, etag: Option<String>, req: &HeaderMap) -> Response {
    let quoted = etag.map(|e| format!("\"{e}\""));
    if let Some(q) = &quoted
        && req.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some(q.as_str())
    {
        return StatusCode::NOT_MODIFIED.into_response();
    }
    let mut resp = bytes.into_response();
    let h = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&mime) {
        h.insert(header::CONTENT_TYPE, v);
    }
    // Revalidate every time; the etag makes that cheap.
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Some(v) = quoted.and_then(|q| HeaderValue::from_str(&q).ok()) {
        h.insert(header::ETAG, v);
    }
    resp
}
