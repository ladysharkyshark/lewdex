//! `/api/v1`: the library as JSON, for frontends other than the built-in
//! pages. `docs/api.md` describes it for the people writing them.
//!
//! What the pages show, from the same lists, so both always agree: every
//! list ends in paths, which [`items`] turns into the one [`Item`] shape.
//! The per-user writes under `/api/v1` are the pages' own (`/api/rating`
//! and so on, see [`userdata::http::routes`]).
//!
//! Within `v1`, fields and routes are only ever added.

use std::{collections::HashMap, sync::Arc, time::SystemTime};

use axum::{
    Json, Router,
    extract::{Path, RawQuery, State},
    routing::{any, get},
};
use serde::Serialize;

use crate::{
    AppState, for_you_list,
    http::{
        access::{LibPath, Principal, Routes},
        reply::{AppError, blocking, no_store},
    },
    index,
    library::{DirEntry, Kind},
    mediaid::MediaId,
    meta::model::StreamInfo,
    parse_browse, parse_for_you, recommend, related,
    search::{
        self,
        http::Params,
        live::{SearchService, doc_of},
    },
    sections,
    userdata::{
        self,
        history::Watch,
        http::{RateResponse, user_of, when, where_is},
    },
    views,
};

pub fn routes(app: AppState, search: Arc<SearchService>) -> Routes {
    Routes {
        api: Router::new()
            .route("/api/v1/search", get(find))
            .with_state((app.clone(), search))
            .merge(
                Router::new()
                    .route("/api/v1/me", get(me))
                    .route("/api/v1/count", get(count))
                    .route("/api/v1/for-you", get(for_you))
                    .route("/api/v1/browse/{*path}", get(browse))
                    .route("/api/v1/items/{*path}", get(details))
                    .route("/api/v1/by-id/{id}", get(details_by_id))
                    .route("/api/v1/liked", get(liked))
                    .route("/api/v1/history", get(history))
                    .route("/api/v1/log", get(log))
                    .with_state(app),
            )
            // Otherwise the pages' `/{section}/{*path}` would answer.
            .route("/api/v1/{*path}", any(|| async { AppError::not_found() }))
            .route_layer(no_store()),
        ..Routes::default()
    }
}

/// One page of a list.
#[derive(Serialize)]
struct Page<T> {
    items: Vec<T>,
    /// `after` for the next page; `None` on the last.
    next: Option<String>,
}

/// A video or photo, as every list has it.
#[derive(Serialize)]
struct Item {
    /// `video` or `photo`.
    #[serde(rename = "type")]
    kind: &'static str,
    path: String,
    /// The content ID, the same wherever the file is moved; `None` until
    /// the hashing pass has read it.
    id: Option<String>,
    /// The embedded title, else the file name.
    title: String,
    performers: Vec<String>,
    studios: Vec<String>,
    /// `YYYY`, `YYYY-MM`, `YYYY-MM-DD` or RFC 3339.
    released: Option<String>,
    added: String,
    size: u64,
    width: Option<u32>,
    height: Option<u32>,
    /// In seconds.
    duration: Option<f64>,
    /// The viewer has played it to the end.
    watched: bool,
    /// Where the viewer left off, in seconds.
    position: Option<f64>,
    file: String,
    thumb: String,
    /// The animated thumbnail; videos only.
    preview: Option<String>,
}

impl Item {
    fn of(r: &index::FileRecord, history: &HashMap<MediaId, Watch>) -> Item {
        let doc = doc_of(r);
        let id = r.content_id();
        let watch = id.and_then(|id| history.get(&id));
        let owned = |names: Vec<&str>| names.into_iter().map(str::to_owned).collect();
        Item {
            kind: r.kind.into(),
            path: r.rel.to_string(),
            id: id.map(|id| id.to_string()),
            title: r.entry().display_name().to_owned(),
            performers: owned(doc.performers),
            studios: owned(doc.studios),
            released: r.released().map(str::to_owned),
            added: when(crate::clock::from_unix_ns(r.added)),
            size: r.size,
            width: doc.shape.map(|(w, _)| w),
            height: doc.shape.map(|(_, h)| h),
            duration: r.meta.snapshot().and_then(|s| s.info.duration_secs),
            watched: watch.is_some_and(|w| w.watched),
            position: watch.and_then(|w| w.resume).map(|d| d.as_secs_f64()),
            file: views::url("/file", &r.rel),
            thumb: views::url("/thumb", &r.rel),
            preview: (r.kind == Kind::Video).then(|| views::url("/preview", &r.rel)),
        }
    }
}

/// The items at `rels`, in order, as `who` (who may see them all) has
/// watched them; files gone since the list was made are left out. Blocking.
fn items<'a>(
    app: &AppState,
    who: &Principal,
    rels: impl IntoIterator<Item = &'a str>,
) -> Vec<Item> {
    let history = app.user_data.history_of(who);
    app.lib.index().with_files(|t| {
        rels.into_iter()
            .filter_map(|rel| Some(Item::of(t.get(t.id_of(rel)?)?, &history)))
            .collect()
    })
}

// ------------------------------------------------------------------ me

#[derive(Serialize)]
struct Me {
    /// Lewdex's version.
    version: &'static str,
    /// `None` for a guest.
    username: Option<String>,
    admin: bool,
    /// Whether watch history is on; `None` for a guest.
    history: Option<bool>,
    /// Whether videos should start at [`Item::position`]; `None` for a guest.
    resume: Option<bool>,
    sections: Vec<Section>,
}

/// A top-level folder, to browse.
#[derive(Serialize)]
struct Section {
    path: String,
    name: String,
    /// A Material Symbols icon name.
    icon: String,
}

async fn me(State(app): State<AppState>, who: Principal) -> Json<Me> {
    let prefs = user_of(&who).ok().map(|u| app.user_data.prefs.get(&u));
    let defs = sections::defs::defs();
    Json(Me {
        version: env!("CARGO_PKG_VERSION"),
        username: who.name().map(str::to_owned),
        admin: who.identity().is_admin(),
        history: prefs.map(|p| p.history),
        resume: prefs.map(userdata::prefs::Prefs::resumes),
        sections: who
            .sections()
            .iter()
            .filter_map(|dir| defs.get(dir))
            .map(|s| Section {
                path: s.dir.clone(),
                name: s.name.clone(),
                icon: s.icon.clone(),
            })
            .collect(),
    })
}

#[derive(Serialize)]
struct Count {
    total: usize,
}

/// Videos and photos in all the sections `who` may see.
async fn count(State(app): State<AppState>, who: Principal) -> Json<Count> {
    let index = app.lib.index();
    Json(Count {
        total: who.sections().iter().map(|s| index.count(s)).sum(),
    })
}

// ------------------------------------------------------------------ lists

#[derive(Serialize)]
struct ForYou {
    /// Ranked for this user, rather than the newest files.
    personal: bool,
    /// The list changed since `after` was handed out, so this is its first
    /// page again: drop the pages before.
    restarted: bool,
    #[serde(flatten)]
    page: Page<Item>,
}

/// `?kind=video` (the default) or `photo`.
async fn for_you(
    State(app): State<AppState>,
    who: Principal,
    RawQuery(query): RawQuery,
) -> Result<Json<ForYou>, AppError> {
    let kind = form_urlencoded::parse(query.as_deref().unwrap_or_default().as_bytes())
        .find(|(k, _)| k == "kind")
        .map_or(Ok(Kind::Video), |(_, v)| v.parse())
        .map_err(|_| AppError::bad_request("kind must be video or photo"))?;
    let (after, _) = parse_for_you(query.as_deref());
    let found = blocking(move || {
        let visible = who.visible_sections();
        let (ranked, _) = for_you_list(&app, who.identity(), visible.as_deref(), kind, None);
        let len = ranked.files.len();
        let same = after.filter(|(token, _)| *token == ranked.token);
        let start = same.map_or(0, |(_, offset)| offset.min(len));
        let end = (start + recommend::foryou::PAGE).min(len);
        ForYou {
            personal: !ranked.newest,
            restarted: after.is_some() && same.is_none(),
            page: Page {
                items: items(&app, &who, ranked.files[start..end].iter().map(|r| &**r)),
                next: (end < len).then(|| format!("{}.{end}", ranked.token)),
            },
        }
    });
    Ok(Json(found.await?))
}

/// What a folder holds: [`Item`]s and folders.
#[derive(Serialize)]
#[serde(untagged)]
enum Entry {
    Folder {
        /// `folder`.
        #[serde(rename = "type")]
        kind: &'static str,
        path: String,
        name: String,
        /// Videos and photos inside, at any depth.
        count: usize,
        /// Their size together.
        size: u64,
        thumb: Option<String>,
    },
    Item(Box<Item>),
}

impl Entry {
    fn folder(d: DirEntry) -> Entry {
        Entry::Folder {
            kind: "folder",
            thumb: d.cover.map(|c| views::url("/thumb", c.rel())),
            path: d.rel,
            name: d.name,
            count: d.count,
            size: d.total,
        }
    }
}

/// `?sort`, `dir`, `folders`, `kind` and `after`, as on the folder's page.
async fn browse(
    State(app): State<AppState>,
    who: Principal,
    LibPath(rel): LibPath,
    RawQuery(query): RawQuery,
) -> Result<Json<Page<Entry>>, AppError> {
    let (query, after, _) =
        parse_browse(query.as_deref()).map_err(|e| AppError::bad_request(e.to_string()))?;
    let request = index::PageRequest {
        order: query.order,
        kind: query.kind,
        after,
        limit: views::PAGE_SIZE,
    };
    let found = blocking(move || {
        let page = app.lib.page(&rel, &request)?;
        let files = page.items.iter().filter_map(|i| match i {
            index::Item::File(f) => Some(f.rel.as_str()),
            index::Item::Dir(_) => None,
        });
        let mut files: HashMap<String, Item> = items(&app, &who, files)
            .into_iter()
            .map(|i| (i.path.clone(), i))
            .collect();
        Some(Page {
            next: page.next.map(|c| c.encode()),
            items: page
                .items
                .into_iter()
                .filter_map(|i| match i {
                    index::Item::Dir(d) => Some(Entry::folder(d)),
                    index::Item::File(f) => files.remove(&f.rel).map(|i| Entry::Item(Box::new(i))),
                })
                .collect(),
        })
    });
    found.await?.map(Json).ok_or_else(AppError::not_found)
}

#[derive(Serialize)]
struct Found {
    /// Matches on all pages.
    total: usize,
    #[serde(flatten)]
    page: Page<Item>,
}

/// The search page's query string (see [`Params`]). No query and no filters
/// finds nothing.
async fn find(
    State((app, search)): State<(AppState, Arc<SearchService>)>,
    who: Principal,
    RawQuery(query): RawQuery,
) -> Result<Json<Found>, AppError> {
    let params = Params::parse(query.as_deref());
    if let Some(bad) = params.bad {
        return Err(AppError::bad_request(bad));
    }
    // The page starts over; an app would loop.
    if let Some(Err(e)) = params.cursor() {
        return Err(AppError::bad_request(e.to_string()));
    }
    let results = search::http::find(&search, &params, &who, |source, id, _| {
        source.rel(id).map(str::to_owned)
    })
    .await?
    .unwrap_or_default();
    let rels = results.items;
    let items = blocking(move || items(&app, &who, rels.iter().map(String::as_str))).await?;
    Ok(Json(Found {
        total: results.total,
        page: Page {
            items,
            next: results.next,
        },
    }))
}

// ------------------------------------------------------------------ one file

#[derive(Serialize)]
struct Details {
    #[serde(flatten)]
    item: Item,
    /// The file's metadata hasn't been read yet; ask again later.
    pending: bool,
    description: Option<String>,
    tags: Vec<String>,
    collections: Vec<String>,
    /// Where the file is from, a URL.
    source: Option<String>,
    /// `MP4`, `Matroska`, `JPEG`, ...
    container: Option<String>,
    streams: Vec<StreamInfo>,
    rating: RateResponse,
    /// [`Item::file`] for a player that can't send the token; anyone with
    /// the link can open it until it expires. Users only.
    signed_file: Option<String>,
    /// More like this.
    related: Vec<Item>,
}

/// The file at `rel`, which `who` may see, in full. Blocking.
fn full(app: &AppState, who: &Principal, rel: &str) -> Option<Details> {
    // Stats the file: the catalogue may not have noticed it is gone.
    let (_, kind, _) = app.lib.media_file(rel)?;
    let record = app
        .lib
        .index()
        .with_files(|t| t.get(t.id_of(rel)?).cloned())?;
    let visible = who.visible_sections();
    let (like, _) = related(
        &app.lib,
        &app.recommend,
        rel,
        kind,
        visible.as_deref(),
        false,
    );
    let doc = doc_of(&record);
    let snapshot = record.meta.snapshot();
    let owned = |names: Vec<&str>| names.into_iter().map(str::to_owned).collect();
    Some(Details {
        item: Item::of(&record, &app.user_data.history_of(who)),
        pending: matches!(record.meta, index::MetaState::Pending),
        description: doc.description.map(str::to_owned),
        tags: owned(doc.tags),
        collections: owned(doc.collections),
        source: snapshot.and_then(|s| s.metadata.source.clone()),
        container: snapshot.map(|s| s.info.container.clone()),
        streams: snapshot.map_or_else(Vec::new, |s| s.info.streams.clone()),
        rating: userdata::http::rating(&app.user_data, who, record.content_id()),
        signed_file: who.identity().user_id().map(|user| {
            let link = app.auth.media_links().mint(rel, user);
            format!("{}?{}", views::url("/file", rel), link.query)
        }),
        related: items(app, who, like.iter().map(|f| f.rel.as_str())),
    })
}

async fn details(
    State(app): State<AppState>,
    who: Principal,
    LibPath(rel): LibPath,
) -> Result<Json<Details>, AppError> {
    let found = blocking(move || full(&app, &who, &rel));
    found.await?.map(Json).ok_or_else(AppError::not_found)
}

/// [`details`] of the file with this content ID, wherever it is now. The
/// guard sees no path here: [`where_is`] checks what `who` may see.
async fn details_by_id(
    State(app): State<AppState>,
    who: Principal,
    Path(id): Path<String>,
) -> Result<Json<Details>, AppError> {
    let id = id.parse().map_err(|_| AppError::not_found())?;
    let found = blocking(move || full(&app, &who, &where_is(&app.media_ids, &who, id)?));
    found.await?.map(Json).ok_or_else(AppError::not_found)
}

// ------------------------------------------------------------------ one's own

/// What a user did with a file, and when.
#[derive(Serialize)]
struct Event {
    /// The file's content ID.
    id: String,
    at: String,
    /// `at` in nanoseconds since the Unix epoch, which `came/delete` takes
    /// (a string: it is past the integers a JavaScript number holds).
    at_ns: String,
    /// `None` when the file is gone or the user may no longer see it.
    item: Option<Item>,
}

/// The files with these content IDs, where `who` may see them. Blocking.
fn by_id(app: &AppState, who: &Principal, ids: impl Iterator<Item = MediaId>) -> Vec<Option<Item>> {
    let rels: Vec<_> = ids.map(|id| where_is(&app.media_ids, who, id)).collect();
    let history = app.user_data.history_of(who);
    app.lib.index().with_files(|t| {
        rels.iter()
            .map(|rel| Some(Item::of(t.get(t.id_of(rel.as_deref()?)?)?, &history)))
            .collect()
    })
}

fn events(app: &AppState, who: &Principal, list: &[(MediaId, SystemTime)]) -> Page<Event> {
    let files = by_id(app, who, list.iter().map(|(id, _)| *id));
    Page {
        items: list
            .iter()
            .zip(files)
            .map(|((id, at), item)| Event {
                id: id.to_string(),
                at: when(*at),
                at_ns: crate::clock::unix_ns(*at).to_string(),
                item,
            })
            .collect(),
        next: None,
    }
}

/// What the user likes and may still see, newest first.
async fn liked(State(app): State<AppState>, who: Principal) -> Result<Json<Page<Item>>, AppError> {
    let user = user_of(&who)?;
    let items = blocking(move || {
        let ids = app.user_data.ratings.liked(&user);
        by_id(&app, &who, ids.into_iter().map(|(id, _)| id))
    })
    .await?;
    Ok(Json(Page {
        items: items.into_iter().flatten().collect(),
        next: None,
    }))
}

/// The watch history, newest first.
async fn history(
    State(app): State<AppState>,
    who: Principal,
) -> Result<Json<Page<Event>>, AppError> {
    let user = user_of(&who)?;
    let page = blocking(move || {
        let entries = app.user_data.history.entries(&user)?;
        let list: Vec<_> = entries.into_iter().map(|w| (w.id, w.at)).collect();
        Ok::<_, std::io::Error>(events(&app, &who, &list))
    });
    Ok(Json(page.await??))
}

/// The orgasm log, newest first.
async fn log(State(app): State<AppState>, who: Principal) -> Result<Json<Page<Event>>, AppError> {
    let user = user_of(&who)?;
    let page = blocking(move || {
        let entries = app.user_data.log.entries(&user)?;
        let list: Vec<_> = entries.into_iter().rev().map(|e| (e.id, e.at)).collect();
        Ok::<_, std::io::Error>(events(&app, &who, &list))
    });
    Ok(Json(page.await??))
}
