//! Routes for likes and dislikes (#48) and the orgasm log (#49), for videos
//! and photos (#64), and the bar on the view page.
//!
//! Only signed-in users can vote, log or see their lists; anyone else gets
//! 404 from these routes, like any hidden section. The file always travels
//! in the request body, never the URL, so the request log (which records
//! method and path) can't say who rated or logged what. Nothing here traces
//! a file, a vote or an entry.

use std::{path::Path, sync::Arc, time::SystemTime};

use axum::{
    Extension, Json, Router,
    extract::State,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use maud::{Html, html};
use serde::{Deserialize, Serialize};
use vaultauth::Identity;

use crate::meta::auth::Principal;

use crate::{
    beer,
    clock::Clock,
    library::{Kind, Library},
    mediaid::{MediaId, worker::MediaIds},
    recommend, views,
};

use super::{
    UserKey,
    orgasms::OrgasmLog,
    ratings::{Ratings, Tally, Vote},
};

/// Everything a user keeps, for the routes and for account removal.
#[derive(Debug)]
pub struct UserData {
    pub ratings: Ratings,
    pub log: OrgasmLog,
}

impl UserData {
    /// Changes whenever `user`'s votes or log change.
    pub fn revision(&self, user: &UserKey) -> u64 {
        // Each part only grows, so the sum changes whenever either does.
        self.ratings
            .revision(user)
            .wrapping_add(self.log.revision(user))
    }

    /// Everything `user` did, as For you signals. A log that can't be read
    /// is reported (never its contents) and left out. Blocking.
    pub fn signals(&self, user: &UserKey) -> Vec<recommend::Event> {
        use recommend::{Event, Signal};
        let mut out: Vec<Event> = self
            .ratings
            .votes(user)
            .into_iter()
            .map(|(id, vote, at)| Event {
                id,
                signal: match vote {
                    Vote::Like => Signal::Like,
                    Vote::Dislike => Signal::Dislike,
                },
                at,
            })
            .collect();
        match self.log.entries(user) {
            Ok(entries) => out.extend(entries.into_iter().map(|e| Event {
                id: e.id,
                signal: Signal::Log,
                at: e.at,
            })),
            Err(error) => {
                tracing::error!(%error, "cannot read a user's orgasm log for For you");
            }
        }
        out
    }

    /// Deletes what `user` kept. Blocking; for `Auth::on_account_removed`.
    pub fn forget(&self, user: &vaultauth::UserId) {
        let Some(key) = UserKey::new(user.as_str()) else {
            return;
        };
        if let Err(error) = super::forget_user(&self.ratings, &self.log, &key) {
            tracing::error!(%error, "cannot delete a removed account's ratings and log");
        }
    }
}

#[derive(Clone)]
pub struct UserState {
    pub lib: Arc<Library>,
    pub ids: Arc<MediaIds>,
    pub data: Arc<UserData>,
    pub clock: Arc<dyn Clock>,
}

/// The global guard (`meta::auth::guard`) already checks the same-origin
/// header on every mutating request.
pub fn router(state: UserState) -> Router {
    Router::new()
        .route("/api/rating", post(rate))
        .route("/api/came", post(came))
        .route("/api/came/delete", post(delete_entry))
        .route("/api/came/clear", post(clear_log))
        .route("/liked", get(liked_page))
        .route("/me/log", get(log_page))
        .route("/static/userdata.js", get(script))
        .with_state(state)
}

fn user_of(identity: &Identity) -> Option<UserKey> {
    UserKey::new(identity.user_id()?.as_str())
}

fn hidden() -> Response {
    (StatusCode::NOT_FOUND, views::not_found()).into_response()
}

fn failed() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Couldn't save that; try again.",
    )
        .into_response()
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

/// The ID of the video or photo at `rel`, hashing it now if needed. `None`
/// if there is no such file (sidecars are not media of their own), it is in
/// a section `who` may not see (the path comes in the body, so the guard's
/// per-path check doesn't cover it), or it can't be read.
async fn media_id(state: &UserState, who: &Principal, rel: &str) -> Option<MediaId> {
    let rel = rel.trim_matches('/').to_owned();
    if !who.can_view(&rel) {
        return None;
    }
    let (lib, ids) = (Arc::clone(&state.lib), Arc::clone(&state.ids));
    blocking(move || {
        let (path, _) = lib.media_file(&rel)?;
        ids.ensure(&rel, &path).ok()
    })
    .await
    .flatten()
}

// ------------------------------------------------------------------ ratings

#[derive(Deserialize)]
struct RateRequest {
    path: String,
    /// `like`, `dislike` or `none`.
    vote: String,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct RateResponse {
    vote: &'static str,
    /// `None` while hidden.
    likes: Option<u32>,
    dislikes: Option<u32>,
    min_votes: u32,
}

fn vote_name(v: Option<Vote>) -> &'static str {
    match v {
        Some(Vote::Like) => "like",
        Some(Vote::Dislike) => "dislike",
        None => "none",
    }
}

async fn rate(
    State(state): State<UserState>,
    Extension(who): Extension<Principal>,
    identity: Identity,
    Json(req): Json<RateRequest>,
) -> Response {
    let Some(user) = user_of(&identity) else {
        return hidden();
    };
    let vote = match req.vote.as_str() {
        "like" => Some(Vote::Like),
        "dislike" => Some(Vote::Dislike),
        "none" => None,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                "vote must be like, dislike or none",
            )
                .into_response();
        }
    };
    let Some(id) = media_id(&state, &who, &req.path).await else {
        return hidden();
    };
    let now = state.clock.now();
    let data = Arc::clone(&state.data);
    let admin = identity.is_admin();
    let done = blocking(move || {
        data.ratings.vote(&user, id, vote, now)?;
        let t = data.ratings.totals(id, admin);
        Ok::<_, std::io::Error>(RateResponse {
            vote: vote_name(data.ratings.vote_of(&user, id)),
            likes: t.map(|t| t.likes),
            dislikes: t.map(|t| t.dislikes),
            min_votes: data.ratings.min_votes(),
        })
    })
    .await;
    match done {
        Some(Ok(r)) => Json(r).into_response(),
        Some(Err(error)) => {
            tracing::error!(%error, "cannot save a vote");
            failed()
        }
        None => failed(),
    }
}

// ------------------------------------------------------------------ the log

#[derive(Deserialize)]
struct CameRequest {
    path: String,
}

async fn came(
    State(state): State<UserState>,
    Extension(who): Extension<Principal>,
    identity: Identity,
    Json(req): Json<CameRequest>,
) -> Response {
    let Some(user) = user_of(&identity) else {
        return hidden();
    };
    let Some(id) = media_id(&state, &who, &req.path).await else {
        return hidden();
    };
    let now = state.clock.now();
    let data = Arc::clone(&state.data);
    let done = blocking(move || {
        data.log.append(&user, id, now)?;
        let count = data
            .log
            .playlist(&user)?
            .into_iter()
            .find(|l| l.id == id)
            .map_or(0, |l| l.count);
        Ok::<_, std::io::Error>(count)
    })
    .await;
    match done {
        Some(Ok(count)) => Json(serde_json::json!({ "count": count })).into_response(),
        Some(Err(error)) => {
            tracing::error!(%error, "cannot add to an orgasm log");
            failed()
        }
        None => failed(),
    }
}

#[derive(Deserialize)]
struct DeleteRequest {
    id: String,
    /// Nanoseconds since the Unix epoch, as the log page gave it (a
    /// string: it is past the integers a JavaScript number holds exactly).
    at: String,
}

async fn delete_entry(
    State(state): State<UserState>,
    identity: Identity,
    Json(req): Json<DeleteRequest>,
) -> Response {
    let Some(user) = user_of(&identity) else {
        return hidden();
    };
    let (Ok(id), Ok(at)) = (req.id.parse::<MediaId>(), req.at.parse::<i64>()) else {
        return (StatusCode::BAD_REQUEST, "bad entry").into_response();
    };
    let data = Arc::clone(&state.data);
    let at = super::from_ns(at);
    match blocking(move || data.log.delete(&user, id, at)).await {
        Some(Ok(true)) => StatusCode::NO_CONTENT.into_response(),
        Some(Ok(false)) => StatusCode::NOT_FOUND.into_response(),
        Some(Err(error)) => {
            tracing::error!(%error, "cannot delete an orgasm log entry");
            failed()
        }
        None => failed(),
    }
}

async fn clear_log(State(state): State<UserState>, identity: Identity) -> Response {
    let Some(user) = user_of(&identity) else {
        return hidden();
    };
    let data = Arc::clone(&state.data);
    match blocking(move || data.log.clear(&user)).await {
        Some(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Some(Err(error)) => {
            tracing::error!(%error, "cannot clear an orgasm log");
            failed()
        }
        None => failed(),
    }
}

// ------------------------------------------------------------------ pages

/// Where the file with `id` is now: the first of its paths that `who` may
/// see, if any.
fn where_is(ids: &MediaIds, who: &Principal, id: MediaId) -> Option<String> {
    ids.store()
        .rels_of(id)
        .into_iter()
        .find(|rel| who.can_view(rel))
}

fn title_of(lib: &Library, rel: &str) -> String {
    lib.index()
        .with_files(|t| t.get(t.id_of(rel)?).map(|r| r.entry().title))
        .flatten()
        .unwrap_or_else(|| rel.rsplit('/').next().unwrap_or(rel).to_owned())
}

fn when(t: SystemTime) -> String {
    let secs = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // UTC; the script shows it in the viewer's local time.
    rfc3339_utc(secs)
}

/// `YYYY-MM-DDTHH:MM:SSZ` for seconds since the Unix epoch.
fn rfc3339_utc(secs: u64) -> String {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Howard Hinnant's civil_from_days, for days since 1970-01-01.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// The page is about one person; no shared cache may keep it.
fn private(page: Html) -> Response {
    let mut resp = page.into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// A file on one of the lists, as `who` may see it: where it is and its
/// title, or nothing if it is gone or hidden.
type Named = Option<(String, String)>;

fn named(s: &UserState, who: &Principal, id: MediaId) -> Named {
    let rel = where_is(&s.ids, who, id)?;
    let title = title_of(&s.lib, &rel);
    Some((rel, title))
}

/// List items split by what they are now. An item that is gone or hidden
/// goes to `gone`: its kind would say something about a file `who` may not
/// see.
struct ByKind<T> {
    videos: Vec<(T, String, String)>,
    photos: Vec<(T, String, String)>,
    gone: Vec<T>,
}

impl<T> FromIterator<(T, Named)> for ByKind<T> {
    fn from_iter<I: IntoIterator<Item = (T, Named)>>(items: I) -> Self {
        let mut out = ByKind {
            videos: Vec::new(),
            photos: Vec::new(),
            gone: Vec::new(),
        };
        for (item, named) in items {
            match named {
                Some((rel, title)) => match Kind::from_path(Path::new(&rel)) {
                    Some(Kind::Video) => out.videos.push((item, rel, title)),
                    Some(Kind::Photo) => out.photos.push((item, rel, title)),
                    None => out.gone.push(item),
                },
                None => out.gone.push(item),
            }
        }
        out
    }
}

impl<T> ByKind<T> {
    fn is_empty(&self) -> bool {
        self.videos.is_empty() && self.photos.is_empty() && self.gone.is_empty()
    }

    /// One `<section id="{prefix}-videos|photos|gone">` per non-empty group,
    /// each a grid of cards; `sub` is the line under a card's title.
    fn sections(&self, prefix: &str, sub: impl Fn(&T) -> Html) -> Html {
        let group = |key: &str, heading: &str, items: &[(T, String, String)], video: bool| {
            html! {
                @if !items.is_empty() {
                    section id=(format!("{prefix}-{key}")) {
                        h2 { (heading) }
                        div.grid {
                            @for (item, rel, title) in items {
                                (views::card_marked(&views::url("/view", rel), Some(rel), title, html! { (title) }, sub(item), video))
                            }
                        }
                    }
                }
            }
        };
        html! {
            (group("videos", "Videos", &self.videos, true))
            (group("photos", "Photos", &self.photos, false))
            @if !self.gone.is_empty() {
                section id=(format!("{prefix}-gone")) {
                    h2 { "Not available" }
                    div.grid {
                        @for item in &self.gone {
                            (views::card_placeholder("Not available", sub(item)))
                        }
                    }
                }
            }
        }
    }
}

async fn liked_page(
    State(state): State<UserState>,
    Extension(who): Extension<Principal>,
    identity: Identity,
) -> Response {
    let Some(user) = user_of(&identity) else {
        return hidden();
    };
    let Some(items) = blocking(move || {
        state
            .data
            .ratings
            .liked(&user)
            .into_iter()
            .map(|(id, _)| ((), named(&state, &who, id)))
            .collect::<ByKind<()>>()
    })
    .await
    else {
        return failed();
    };
    private(views::page(
        "Liked",
        html! {
            h1 { "Liked" }
            @if items.is_empty() {
                p.empty { "Nothing yet. Like a video or a photo and it shows up here." }
            } @else {
                (items.sections("liked", |()| html! {}))
            }
        },
    ))
}

async fn log_page(
    State(state): State<UserState>,
    Extension(who): Extension<Principal>,
    identity: Identity,
) -> Response {
    let Some(user) = user_of(&identity) else {
        return hidden();
    };
    let Some(Ok((playlist, entries))) = blocking(move || {
        let s = &state;
        let playlist: ByKind<_> = s
            .data
            .log
            .playlist(&user)?
            .into_iter()
            .map(|l| (l, named(s, &who, l.id)))
            .collect();
        let mut entries: Vec<_> = s.data.log.entries(&user)?;
        entries.reverse(); // newest first
        let entries: Vec<_> = entries
            .into_iter()
            .map(|e| (e, named(s, &who, e.id)))
            .collect();
        Ok::<_, std::io::Error>((playlist, entries))
    })
    .await
    else {
        return failed();
    };
    private(views::page_with(
        "My log",
        html! { script type="module" src="/static/userdata.js" {} },
        html! {
            h1 { "My log" }
            p.row.private-note { (beer::icon("lock")) "Only you can see this page." }
            @if entries.is_empty() {
                p.empty { "Nothing logged yet." }
            } @else {
                (playlist.sections("log", |l| html! { (l.count) "×" }))
                section id="log-entries" {
                    h2 { "Log" }
                    ul.list.border.orgasmlog {
                        @for (e, named) in &entries {
                            li {
                                (beer::icon("water_drop"))
                                div.max {
                                    // Not a lone child: Beer drops the row padding
                                    // of a list item holding an `a:only-child`.
                                    @if let Some((rel, title)) = named {
                                        a.truncate href=(views::url("/view", rel)) title=(title) { (title) }
                                    } @else {
                                        span.gone { "Not available" }
                                    }
                                    time.small-text datetime=(when(e.at)) { (when(e.at)) }
                                }
                                button.circle.transparent type="button" title="Delete this entry" aria-label="Delete this entry" data-delete-id=(e.id) data-delete-at=(super::to_ns(e.at)) {
                                    (beer::icon("delete"))
                                }
                            }
                        }
                    }
                    nav.clear-log {
                        button.border.error-border.error-text type="button" data-clear-log {
                            (beer::icon("delete_sweep")) span { "Delete the whole log" }
                        }
                    }
                }
            }
        },
    ))
}

async fn script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../../static/userdata.js"),
    )
}

// ------------------------------------------------------------------ view page

/// The rating and log controls under a video or photo. Totals are shown to
/// everyone (hidden below the minimum, except to admins); the buttons only
/// to users.
pub fn bar(
    state: &UserState,
    identity: &Identity,
    rel: &str,
    kind: Kind,
    id: Option<MediaId>,
) -> Html {
    let data = &state.data;
    let totals: Option<Tally> = id.and_then(|id| data.ratings.totals(id, identity.is_admin()));
    let user = user_of(identity);
    let mine = user
        .as_ref()
        .zip(id)
        .and_then(|(u, id)| data.ratings.vote_of(u, id));
    let pressed = |v: Vote| if mine == Some(v) { "true" } else { "false" };
    let min = data.ratings.min_votes();
    // Below the minimum the counts stay empty and the tooltip says why.
    let (likes, dislikes) = totals.map_or((String::new(), String::new()), |t| {
        (t.likes.to_string(), t.dislikes.to_string())
    });
    let hidden_note = format!("Ratings show after {min} votes");
    let noun = match kind {
        Kind::Video => "video",
        Kind::Photo => "photo",
    };
    let tip = |what: &str| match totals {
        Some(_) => what.to_owned(),
        None => format!("{what} · {hidden_note}"),
    };
    html! {
        div.userbar data-path=(rel) data-kind=(noun) data-min-votes=(min) {
            // A Beer connected button group. The pressed vote is styled
            // from `aria-pressed` (`static/userdata.js` flips it).
            nav.group.connected.rating role="group" aria-label="Rating" data-totals title=[totals.is_none().then_some(&hidden_note)] {
                @if user.is_some() {
                    button.rate type="button" data-vote="like" aria-pressed=(pressed(Vote::Like)) title=(tip("Like")) aria-label="Like" {
                        (beer::icon("thumb_up")) span.count data-likes { (likes) }
                    }
                    button.rate type="button" data-vote="dislike" aria-pressed=(pressed(Vote::Dislike)) title=(tip("Dislike")) aria-label="Dislike" {
                        (beer::icon("thumb_down")) span.count data-dislikes { (dislikes) }
                    }
                } @else {
                    span.button.rate.static title=(tip("Likes")) { (beer::icon("thumb_up")) span.count data-likes { (likes) } }
                    span.button.rate.static title=(tip("Dislikes")) { (beer::icon("thumb_down")) span.count data-dislikes { (dislikes) } }
                }
            }
            @if user.is_some() {
                button.circle.fill.came type="button" data-came title=(format!("I came (adds this {noun} to your private log)")) aria-label="I came" {
                    (beer::icon("water_drop")) span.count data-came-count {}
                }
            }
        }
        @if user.is_some() { script type="module" src="/static/userdata.js" {} }
    }
}
