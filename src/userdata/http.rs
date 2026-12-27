//! Routes for likes and dislikes (#48) and the orgasm log (#49), for videos
//! and photos (#64), watch history and preferences (#52), and the bar on
//! the view page.
//!
//! Only signed-in users can vote, log or see their lists; anyone else gets
//! 404 from these routes, like any hidden section. The file always travels
//! in the request body, never the URL, so the request log (which records
//! method and path) can't say who rated or logged what. Nothing here traces
//! a file, a vote or an entry.

use std::{
    collections::HashMap,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};

use axum::{
    Form, Json, Router,
    extract::{RawQuery, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use maud::{Html, html};
use serde::{Deserialize, Serialize};

use crate::{
    beer,
    clock::Clock,
    http::{
        access::{Access, Principal, Routes},
        assets,
        reply::{self, AppError, blocking, no_store},
    },
    library::{Kind, Library},
    mediaid::{BadMediaId, MediaId, worker::MediaIds},
    recommend,
    views::{self, Mark},
};

use super::{
    UserKey,
    history::{Bounds, History, Watch},
    orgasms::OrgasmLog,
    prefs::{PrefStore, Prefs},
    ratings::{Ratings, Tally, Vote},
};

/// Everything a user keeps, for the routes and for account removal.
#[derive(Debug)]
pub struct UserData {
    pub ratings: Ratings,
    pub log: OrgasmLog,
    pub history: History,
    pub prefs: PrefStore,
}

impl UserData {
    /// Changes whenever `user`'s votes, log or watched videos change.
    pub fn revision(&self, user: &UserKey) -> u64 {
        // Each part only grows, so the sum changes whenever any does.
        self.ratings
            .revision(user)
            .wrapping_add(self.log.revision(user))
            .wrapping_add(self.history.revision(user))
    }

    /// Everything `user` did, as For you signals. A log or history that
    /// can't be read is reported (never its contents) and left out.
    /// Blocking.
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
        match self.history.entries(user) {
            Ok(entries) => out.extend(entries.into_iter().filter(|w| w.watched).map(|w| Event {
                id: w.id,
                signal: Signal::Watched,
                at: w.at,
            })),
            Err(error) => {
                tracing::error!(%error, "cannot read a user's watch history for For you");
            }
        }
        out
    }

    /// What `who` has watched or started, to mark on cards; nothing for
    /// guests. A history that can't be read is reported (never its contents)
    /// and marks nothing. Blocking.
    pub fn history_of(&self, who: &Principal) -> HashMap<MediaId, Watch> {
        let Ok(user) = user_of(who) else {
            return HashMap::new();
        };
        self.history.by_id(&user).unwrap_or_else(|error| {
            tracing::error!(%error, "cannot read a user's watch history for cards");
            HashMap::new()
        })
    }

    /// Deletes what `user` kept. Blocking; for `Auth::on_account_removed`.
    pub fn forget(&self, user: &vaultauth::UserId) {
        let Some(key) = UserKey::new(user.as_str()) else {
            return;
        };
        if let Err(error) = super::forget_user(self, &key) {
            tracing::error!(%error, "cannot delete what a removed account kept");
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

/// For the shared log: who signed a link and what they may see.
#[derive(Clone)]
struct SharedLog {
    state: UserState,
    access: Access,
}

/// Nothing here is kept by any cache: it is one user's own.
pub fn routes(state: UserState, access: Access) -> Routes {
    let shared = SharedLog {
        state: state.clone(),
        access,
    };
    let own = Router::new()
        .route("/rating", post(rate))
        .route("/came", post(came))
        .route("/came/delete", post(delete_entry))
        .route("/came/clear", post(clear_log))
        .route("/watch", post(watch))
        .route("/history/delete", post(delete_watch))
        .route("/history/clear", post(clear_history));
    Routes {
        // Anyone holding a link: the handler checks it.
        public: Router::new()
            .route("/log/shared", get(shared_log_page))
            .route_layer(no_store())
            .route_layer(middleware::map_response(reply::html_errors))
            .with_state(shared.clone()),
        // For the pages' scripts, and for other frontends (`crate::api`).
        api: Router::new()
            .nest("/api", own.clone())
            .nest("/api/v1", own)
            .route_layer(no_store())
            .with_state(state.clone()),
        pages: Router::new()
            .route("/liked", get(liked_page))
            .route("/me/log", get(log_page))
            .route("/me/log/share", get(share_log).with_state(shared))
            .route("/me/history", get(history_page))
            .route("/account/preferences", post(set_prefs))
            .route_layer(no_store())
            .with_state(state),
        ..Routes::default()
    }
}

/// The signed-in user's key; anyone else is answered 404.
pub fn user_of(who: &Principal) -> Result<UserKey, AppError> {
    who.identity()
        .user_id()
        .and_then(|id| UserKey::new(id.as_str()))
        .ok_or_else(AppError::not_found)
}

/// The ID of the video or photo at `rel`, hashing it now if needed. `None`
/// if there is no such file (sidecars are not media of their own), it is in
/// a section `who` may not see (the path comes in the body, so the guard's
/// per-path check doesn't cover it), or it can't be read.
async fn media_id(state: &UserState, who: &Principal, rel: &str) -> Result<MediaId, AppError> {
    let rel = rel.trim_matches('/').to_owned();
    if !who.can_view(&rel) {
        return Err(AppError::not_found());
    }
    let (lib, ids) = (Arc::clone(&state.lib), Arc::clone(&state.ids));
    blocking(move || {
        let (path, ..) = lib.media_file(&rel)?;
        ids.pass().ensure(&rel, &path).ok()
    })
    .await?
    .ok_or_else(AppError::not_found)
}

/// The file a request is about, by exactly one of its path and its content
/// ID (which an app saves, and needn't look up again as the file moves).
#[derive(Deserialize)]
struct Target {
    path: Option<String>,
    id: Option<String>,
}

impl Target {
    /// The path to act on, and the ID if that is what was sent: then the path
    /// is one `who` may see. A path that was sent is still to be checked, by
    /// [`media_id`].
    fn resolve(
        self,
        state: &UserState,
        who: &Principal,
    ) -> Result<(String, Option<MediaId>), AppError> {
        match (self.path, self.id) {
            (Some(rel), None) => Ok((rel, None)),
            (None, Some(id)) => {
                let id = id
                    .parse()
                    .map_err(|e: BadMediaId| AppError::bad_request(e.to_string()))?;
                let rel = where_is(&state.ids, who, id).ok_or_else(AppError::not_found)?;
                Ok((rel, Some(id)))
            }
            _ => Err(AppError::bad_request("send either path or id")),
        }
    }
}

// ------------------------------------------------------------------ ratings

#[derive(Deserialize)]
struct RateRequest {
    #[serde(flatten)]
    file: Target,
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

/// `like`, `dislike` or `none`.
fn vote_name(v: Option<Vote>) -> &'static str {
    v.map_or("none", Into::into)
}

/// `who`'s vote on the file with `id`, and its totals as they may see them.
pub fn rating(data: &UserData, who: &Principal, id: Option<MediaId>) -> RateResponse {
    let t = id.and_then(|id| data.ratings.totals(id, who.identity().is_admin()));
    let vote = user_of(who)
        .ok()
        .zip(id)
        .and_then(|(user, id)| data.ratings.vote_of(&user, id));
    RateResponse {
        vote: vote_name(vote),
        likes: t.map(|t| t.likes),
        dislikes: t.map(|t| t.dislikes),
        min_votes: data.ratings.min_votes(),
    }
}

async fn rate(
    State(state): State<UserState>,
    who: Principal,
    Json(req): Json<RateRequest>,
) -> Result<Json<RateResponse>, AppError> {
    let user = user_of(&who)?;
    let vote = match req.vote.as_str() {
        "none" => None,
        v => Some(
            v.parse()
                .map_err(|_| AppError::bad_request("vote must be like, dislike or none"))?,
        ),
    };
    let id = match req.file.resolve(&state, &who)? {
        (_, Some(id)) => id,
        (rel, None) => media_id(&state, &who, &rel).await?,
    };
    let now = state.clock.now();
    let data = Arc::clone(&state.data);
    let done = blocking(move || {
        data.ratings.vote(&user, id, vote, now)?;
        Ok::<_, std::io::Error>(rating(&data, &who, Some(id)))
    })
    .await??;
    Ok(Json(done))
}

// ------------------------------------------------------------------ the log

#[derive(Deserialize)]
struct CameRequest {
    path: String,
}

async fn came(
    State(state): State<UserState>,
    who: Principal,
    Json(req): Json<CameRequest>,
) -> Result<Response, AppError> {
    let user = user_of(&who)?;
    let id = media_id(&state, &who, &req.path).await?;
    let now = state.clock.now();
    let data = Arc::clone(&state.data);
    let count = blocking(move || {
        data.log.append(&user, id, now)?;
        let count = data
            .log
            .playlist(&user)?
            .into_iter()
            .find(|l| l.id == id)
            .map_or(0, |l| l.count);
        Ok::<_, std::io::Error>(count)
    })
    .await??;
    Ok(Json(serde_json::json!({ "count": count })).into_response())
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
    who: Principal,
    Json(req): Json<DeleteRequest>,
) -> Result<StatusCode, AppError> {
    let user = user_of(&who)?;
    let (Ok(id), Ok(at)) = (req.id.parse::<MediaId>(), req.at.parse::<i64>()) else {
        return Err(AppError::bad_request("bad entry"));
    };
    let data = Arc::clone(&state.data);
    let at = crate::clock::from_unix_ns(at);
    if blocking(move || data.log.delete(&user, id, at)).await?? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AppError::not_found())
    }
}

async fn clear_log(State(state): State<UserState>, who: Principal) -> Result<StatusCode, AppError> {
    let user = user_of(&who)?;
    let data = Arc::clone(&state.data);
    blocking(move || data.log.clear(&user)).await??;
    Ok(StatusCode::NO_CONTENT)
}

// ------------------------------------------------------------------ history

#[derive(Deserialize)]
struct WatchRequest {
    #[serde(flatten)]
    file: Target,
    /// Where the player is, and how long the video is, in seconds.
    position: f64,
    duration: f64,
}

/// The player's position report. Recorded only while the user keeps a
/// history; answered 204 either way, so the player needn't know.
async fn watch(
    State(state): State<UserState>,
    who: Principal,
    Json(req): Json<WatchRequest>,
) -> Result<StatusCode, AppError> {
    let user = user_of(&who)?;
    let secs = |s: f64| Duration::try_from_secs_f64(s).ok();
    let (Some(position), Some(duration)) = (secs(req.position), secs(req.duration)) else {
        return Err(AppError::bad_request(
            "position and duration must be seconds",
        ));
    };
    let (rel, id) = req.file.resolve(&state, &who)?;
    if !Kind::from_path(Path::new(&rel)).is_some_and(|k| k == Kind::Video) {
        return Err(AppError::not_found());
    }
    if !state.data.prefs.get(&user).history {
        return Ok(StatusCode::NO_CONTENT);
    }
    let id = match id {
        Some(id) => id,
        None => media_id(&state, &who, &rel).await?,
    };
    let now = state.clock.now();
    let data = Arc::clone(&state.data);
    blocking(move || data.history.report(&user, id, position, duration, now)).await??;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct WatchDeleteRequest {
    id: String,
}

async fn delete_watch(
    State(state): State<UserState>,
    who: Principal,
    Json(req): Json<WatchDeleteRequest>,
) -> Result<StatusCode, AppError> {
    let user = user_of(&who)?;
    let id = req
        .id
        .parse::<MediaId>()
        .map_err(|_| AppError::bad_request("bad entry"))?;
    let data = Arc::clone(&state.data);
    if blocking(move || data.history.delete(&user, id)).await?? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AppError::not_found())
    }
}

async fn clear_history(
    State(state): State<UserState>,
    who: Principal,
) -> Result<StatusCode, AppError> {
    let user = user_of(&who)?;
    let data = Arc::clone(&state.data);
    blocking(move || data.history.clear(&user)).await??;
    Ok(StatusCode::NO_CONTENT)
}

/// What the player on the view page does for `who`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Playback {
    /// Report the position (the user keeps a history).
    pub record: bool,
    /// Start here (the user resumes, and left off here).
    pub resume: Option<Duration>,
    /// Which positions count as started and as watched.
    pub bounds: Bounds,
}

/// [`Playback`] for `who` on the video with `id`. Blocking (it may read the
/// user's history the first time).
pub fn playback(data: &UserData, who: &Principal, id: Option<MediaId>) -> Playback {
    let Ok(user) = user_of(who) else {
        return Playback::default();
    };
    let prefs = data.prefs.get(&user);
    let resume = id.filter(|_| prefs.resumes()).and_then(|id| {
        data.history
            .resume_at(&user, id)
            .inspect_err(|error| tracing::error!(%error, "cannot read a user's watch history"))
            .ok()
            .flatten()
    });
    Playback {
        record: prefs.history,
        resume,
        bounds: data.history.bounds(),
    }
}

// ------------------------------------------------------------------ preferences

/// The preferences form: a checkbox is in the body only when ticked.
#[derive(Deserialize)]
struct PrefsForm {
    history: Option<String>,
    resume: Option<String>,
}

async fn set_prefs(
    State(state): State<UserState>,
    who: Principal,
    Form(form): Form<PrefsForm>,
) -> Result<Redirect, AppError> {
    let user = user_of(&who)?;
    let prefs = Prefs {
        history: form.history.is_some(),
        resume: form.resume.is_some(),
    };
    let data = Arc::clone(&state.data);
    blocking(move || data.prefs.set(&user, prefs)).await??;
    Ok(Redirect::to("/account#preferences"))
}

/// The Preferences section of the account page, for `user`. Reads only
/// memory.
pub fn prefs_section(data: &UserData, user: &vaultauth::UserId) -> Html {
    let Some(key) = UserKey::new(user.as_str()) else {
        return html! {};
    };
    let p = data.prefs.get(&key);
    let b = data.history.bounds();
    html! {
        h2 #preferences { "Preferences" }
        form.prefs method="post" action="/account/preferences" {
            label.checkbox {
                input type="checkbox" name="history" checked[p.history];
                span { "Keep my watch history" }
            }
            p.small-text {
                "Only you can see it, on " a href="/me/history" { "History" } ". "
                "Turning it off stops recording; what's there stays until you clear it."
            }
            label.checkbox {
                input type="checkbox" name="resume" checked[p.resume];
                span { "Resume videos where I left off" }
            }
            p.small-text {
                "Needs the watch history. Videos shorter than " (minutes(b.min_secs))
                " start from the beginning, and so do ones you stopped in the first "
                (b.min_pct) "% or played past " (b.max_pct) "% of."
            }
            div.row.right-align { button type="submit" { "Save preferences" } }
        }
    }
}

/// `5 minutes`, `90 seconds`.
fn minutes(secs: f64) -> String {
    if secs >= 60.0 && secs % 60.0 == 0.0 {
        let m = secs / 60.0;
        format!("{m} minute{}", if m == 1.0 { "" } else { "s" })
    } else {
        format!("{secs} second{}", if secs == 1.0 { "" } else { "s" })
    }
}

// ------------------------------------------------------------------ pages

/// Where the file with `id` is now: the first of its paths that `who` may
/// see, if any.
pub fn where_is(ids: &MediaIds, who: &Principal, id: MediaId) -> Option<String> {
    ids.pass()
        .store()
        .rels_of(id)
        .into_iter()
        .find(|rel| who.can_view(rel))
}

/// The title of the file at `rel` (else its name) and its shape
/// ([`crate::library::FileEntry::shape`]).
fn title_of(lib: &Library, rel: &str) -> (String, Option<(u32, u32)>) {
    let (title, shape) = lib
        .index()
        .with_files(|t| t.get(t.id_of(rel)?).map(|r| (r.entry().title, r.shape())))
        .unwrap_or_default();
    let title = title.unwrap_or_else(|| rel.rsplit('/').next().unwrap_or(rel).to_owned());
    (title, shape)
}

/// `YYYY-MM-DDTHH:MM:SSZ`, in UTC; the script shows it in the viewer's
/// local time.
pub fn when(t: SystemTime) -> String {
    let secs = i64::try_from(crate::clock::unix_secs(t)).unwrap_or(i64::MAX);
    time::OffsetDateTime::from_unix_timestamp(secs)
        .ok()
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

/// A file on one of the lists, as `who` may see it: where it is and its
/// title and shape, or else what to show instead ([`DELETED`] or
/// [`NOT_AVAILABLE`]).
type Named = Result<(String, String, Option<(u32, u32)>), &'static str>;

/// What a list shows for a file no longer in the library (#214).
const DELETED: &str = "Deleted";
/// What a list shows for a file `who` may no longer see.
const NOT_AVAILABLE: &str = "Not available";

fn named(s: &UserState, who: &Principal, id: MediaId) -> Named {
    let Some(rel) = where_is(&s.ids, who, id) else {
        return Err(if s.ids.pass().store().contains_id(id) {
            NOT_AVAILABLE
        } else {
            DELETED
        });
    };
    let (title, shape) = title_of(&s.lib, &rel);
    Ok((rel, title, shape))
}

/// A list item that `who` may see, with its rel, title and shape.
type Shown<T> = (T, String, String, Option<(u32, u32)>);

/// List items split by what they are now. An item that is gone or hidden
/// goes to `gone`, with what to show for it: its kind would say something
/// about a file `who` may not see.
struct ByKind<T> {
    videos: Vec<Shown<T>>,
    photos: Vec<Shown<T>>,
    gone: Vec<(T, &'static str)>,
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
                Ok((rel, title, shape)) => match Kind::from_path(Path::new(&rel)) {
                    Some(Kind::Video) => out.videos.push((item, rel, title, shape)),
                    Some(Kind::Photo) => out.photos.push((item, rel, title, shape)),
                    None => out.gone.push((item, NOT_AVAILABLE)),
                },
                Err(label) => out.gone.push((item, label)),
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
    /// each a grid of cards; `sub` is the line under a card's title, and
    /// `id` the item's file, marked by what `history` says.
    fn sections(
        &self,
        prefix: &str,
        history: &HashMap<MediaId, Watch>,
        id: impl Fn(&T) -> MediaId,
        sub: impl Fn(&T) -> Html,
    ) -> Html {
        let group = |key: &str, heading: &str, items: &[Shown<T>], kind: Kind| {
            html! {
                @if !items.is_empty() {
                    section id=(format!("{prefix}-{key}")) {
                        h2 { (heading) }
                        div.grid {
                            @for (item, rel, title, shape) in items {
                                (views::card_marked(&views::url("/view", rel), Some(rel), *shape, title, html! { (title) }, sub(item), Mark::of(kind, Some(id(item)), history)))
                            }
                        }
                    }
                }
            }
        };
        html! {
            (group("videos", "Videos", &self.videos, Kind::Video))
            (group("photos", "Photos", &self.photos, Kind::Photo))
            @if !self.gone.is_empty() {
                section id=(format!("{prefix}-gone")) {
                    h2 { "Not available" }
                    div.grid {
                        @for (item, label) in &self.gone {
                            (views::card_placeholder(label, sub(item)))
                        }
                    }
                }
            }
        }
    }
}

async fn liked_page(State(state): State<UserState>, who: Principal) -> Result<Html, AppError> {
    let user = user_of(&who)?;
    let (items, history) = blocking(move || {
        let items: ByKind<MediaId> = state
            .data
            .ratings
            .liked(&user)
            .into_iter()
            .map(|(id, _)| (id, named(&state, &who, id)))
            .collect();
        (items, state.data.history_of(&who))
    })
    .await?;
    Ok(views::page(
        "Liked",
        html! {
            h1 { "Liked" }
            @if items.is_empty() {
                p.empty { "Nothing yet. Like a video or a photo and it shows up here." }
            } @else {
                (items.sections("liked", &history, |id| *id, |_| html! {}))
            }
        },
    ))
}

async fn log_page(State(state): State<UserState>, who: Principal) -> Result<Html, AppError> {
    let user = user_of(&who)?;
    let (playlist, entries, history) = blocking(move || {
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
        Ok::<_, std::io::Error>((playlist, entries, s.data.history_of(&who)))
    })
    .await??;
    Ok(views::page_with(
        "My log",
        html! { script type="module" src=(assets::url("userdata.js")) {} },
        html! {
            h1 { "My log" }
            p.row.private-note {
                (beer::icon("lock")) "Only you can see this page, unless you share it."
            }
            nav.share-log {
                a.button.border href="/me/log/share" rel="nofollow" { (beer::icon("share")) span { "Share my log" } }
            }
            @if entries.is_empty() {
                p.empty { "Nothing logged yet." }
            } @else {
                (playlist.sections("log", &history, |l| l.id, |l| html! { (l.count) "×" }))
                section id="log-entries" {
                    h2 { "Log" }
                    ul.list.border.orgasmlog {
                        @for (e, named) in &entries {
                            li {
                                (beer::icon("water_drop"))
                                div.max {
                                    // Not a lone child: Beer drops the row padding
                                    // of a list item holding an `a:only-child`.
                                    @match named {
                                        Ok((rel, title, _)) => {
                                            a.truncate href=(views::url("/view", rel)) title=(title) { (title) }
                                        }
                                        Err(label) => { span.gone { (label) } }
                                    }
                                    time.small-text datetime=(when(e.at)) { (when(e.at)) }
                                }
                                button.circle.transparent type="button" title="Delete this entry" aria-label="Delete this entry" data-delete-id=(e.id) data-delete-at=(crate::clock::unix_ns(e.at)) {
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

/// Mints a signed link to the user's own log. Like `/share`, minting
/// stores nothing, so a plain `GET` is safe.
async fn share_log(State(shared): State<SharedLog>, who: Principal) -> Result<Html, AppError> {
    let Some(user) = who.identity().user_id() else {
        return Err(AppError::not_found());
    };
    let links = &shared.access.links;
    let link = format!("/log/shared?{}", links.mint_log(user).query);
    tracing::debug!(user = %user, "signed log link minted");
    let days = links.ttl().as_secs().div_ceil(86_400);
    Ok(views::page_with(
        "Share my log",
        html! { script type="module" src=(assets::url("share.js")) {} },
        html! {
            section.share {
                h1 { "Share my log" }
                p {
                    "Anyone with this link can see your log, the time of each entry and the title of each file, without logging in, for "
                    (days) @if days == 1 { " day" } @else { " days" }
                    ". It doesn't let them open or play the files. It stops working sooner if you revoke your shared links, log out everywhere or change your password, or if your account is removed."
                }
                p.wrapany { a.link href=(link) rel="noreferrer" { (link) } }
                nav.share-actions {
                    button type="button" data-copy=(link) hidden { (beer::icon("content_copy")) span { "Copy link" } }
                    a.button.border href="/me/log" { (beer::icon("arrow_back")) span { "Back" } }
                }
            }
        },
    ))
}

/// A log opened with a signed link: each entry's time and, where the
/// link's user may still see the file, its title. Nothing links to the
/// files. Anything but a genuine, unexpired link is answered 404.
async fn shared_log_page(
    State(shared): State<SharedLog>,
    RawQuery(query): RawQuery,
) -> Result<Html, AppError> {
    let owner = query
        .and_then(|q| shared.access.links.verify_log(&q))
        .and_then(|id| shared.access.as_user(id))
        .ok_or_else(AppError::not_found)?;
    let user = user_of(&owner)?;
    let name = owner.name().unwrap_or("Someone").to_owned();
    let entries = blocking(move || {
        let s = &shared.state;
        let mut entries = s.data.log.entries(&user)?;
        entries.reverse(); // newest first
        Ok::<_, std::io::Error>(
            entries
                .into_iter()
                .map(|e| (e.at, named(s, &owner, e.id).map(|(_, title, _)| title)))
                .collect::<Vec<_>>(),
        )
    })
    .await??;
    let title = format!("{name}\u{2019}s log");
    Ok(views::page_with(
        &title,
        html! {
            script type="module" src=(assets::url("userdata.js")) {}
            meta name="robots" content="noindex";
        },
        html! {
            h1 { (title) }
            @if entries.is_empty() {
                p.empty { "Nothing logged yet." }
            } @else {
                section id="log-entries" {
                    ul.list.border.orgasmlog {
                        @for (at, title) in &entries {
                            li {
                                (beer::icon("water_drop"))
                                div.max {
                                    @match title {
                                        Ok(title) => { div.truncate title=(title) { (title) } }
                                        Err(label) => { span.gone { (label) } }
                                    }
                                    time.small-text datetime=(when(*at)) { (when(*at)) }
                                }
                            }
                        }
                    }
                }
            }
        },
    ))
}

async fn history_page(State(state): State<UserState>, who: Principal) -> Result<Html, AppError> {
    let user = user_of(&who)?;
    let (on, entries) = blocking(move || {
        let s = &state;
        let on = s.data.prefs.get(&user).history;
        let entries: Vec<(Watch, Named)> = s
            .data
            .history
            .entries(&user)?
            .into_iter()
            .map(|w| (w, named(s, &who, w.id)))
            .collect();
        Ok::<_, std::io::Error>((on, entries))
    })
    .await??;
    Ok(views::page_with(
        "History",
        html! { script type="module" src=(assets::url("userdata.js")) {} },
        html! {
            h1 { "History" }
            p.row.private-note { (beer::icon("lock")) "Only you can see this page." }
            @if !on {
                p.row.history-off {
                    (beer::icon("pause_circle"))
                    span { "Your watch history is off. Turn it on in " a href="/account#preferences" { "your account" } "." }
                }
            }
            @if entries.is_empty() {
                p.empty { "Nothing watched yet." }
            } @else {
                ul.list.border.watchlog {
                    @for (w, named) in &entries {
                        li {
                            (beer::icon(if w.watched { "check_circle" } else { "play_circle" }))
                            div.max {
                                @match named {
                                    Ok((rel, title, _)) => {
                                        a.truncate href=(views::url("/view", rel)) title=(title) { (title) }
                                    }
                                    Err(label) => { span.gone { (label) } }
                                }
                                div.small-text {
                                    time datetime=(when(w.at)) { (when(w.at)) }
                                    @if w.watched { " · watched" }
                                    @if let Some(at) = w.resume { " · stopped at " (clock_time(at)) }
                                }
                            }
                            button.circle.transparent type="button" title="Delete this entry" aria-label="Delete this entry" data-unwatch-id=(w.id) {
                                (beer::icon("delete"))
                            }
                        }
                    }
                }
                nav.clear-log {
                    button.border.error-border.error-text type="button" data-clear-history {
                        (beer::icon("delete_sweep")) span { "Clear the whole history" }
                    }
                }
            }
        },
    ))
}

/// `1:02:03`, `4:05`.
fn clock_time(d: Duration) -> String {
    let s = d.as_secs();
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

// ------------------------------------------------------------------ view page

/// The rating and log controls under a video or photo. Totals are shown to
/// everyone (hidden below the minimum, except to admins); the buttons only
/// to users.
///
/// `playback` comes from [`playback`]: the bar tells the player (through
/// `static/userdata.js`) whether to report its position and where to start.
pub fn bar(
    state: &UserState,
    who: &Principal,
    rel: &str,
    kind: Kind,
    id: Option<MediaId>,
    playback: Playback,
) -> Html {
    let data = &state.data;
    let totals: Option<Tally> =
        id.and_then(|id| data.ratings.totals(id, who.identity().is_admin()));
    let user = user_of(who).ok();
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
        div.userbar data-path=(rel) data-kind=(noun) data-min-votes=(min)
            data-record[kind == Kind::Video && playback.record]
            data-started-pct=(playback.bounds.min_pct) data-watched-pct=(playback.bounds.max_pct)
            data-resume=[playback.resume.map(|d| d.as_secs_f64())] {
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
        @if user.is_some() { script type="module" src=(assets::url("userdata.js")) {} }
    }
}

#[cfg(test)]
mod when_tests {
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn clock_times_and_minutes() {
        use super::{Duration, clock_time, minutes};
        assert_eq!(clock_time(Duration::from_secs(245)), "4:05");
        assert_eq!(clock_time(Duration::from_secs(3723)), "1:02:03");
        assert_eq!(minutes(300.0), "5 minutes");
        assert_eq!(minutes(60.0), "1 minute");
        assert_eq!(minutes(90.0), "90 seconds");
    }

    #[test]
    fn log_times_are_rfc3339_utc_to_the_second() {
        let t = UNIX_EPOCH + Duration::from_millis(1_766_210_400_250);
        assert_eq!(super::when(t), "2025-12-20T06:00:00Z");
        assert_eq!(super::when(UNIX_EPOCH), "1970-01-01T00:00:00Z");
    }
}
