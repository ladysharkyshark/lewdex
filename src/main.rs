// Denied, not forbidden: ffmpeg::run needs one `unsafe` for `pre_exec`.
#![deny(unsafe_code)]

mod api;
mod beer;
mod cachekey;
mod cli;
mod clock;
mod ffmpeg;
mod flushed;
mod generation;
mod http;
mod index;
mod janitor;
mod library;
mod limits;
mod mediaid;
mod meta;
mod pass;
mod recommend;
mod search;
mod sections;
mod security;
mod server;
mod settings;
mod similarity;
mod slots;
mod tasks;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "used by the catalogue and search work that follows"
    )
)]
mod text;
mod thumb_jobs;
mod thumbs;
mod trash;
mod userdata;
mod views;

#[cfg(test)]
mod route_tests;
#[cfg(test)]
mod testutil;

use std::{
    path::{Path as FsPath, PathBuf},
    sync::Arc,
};

use axum::{
    Form, Router,
    body::Body,
    extract::{RawQuery, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use percent_encoding::utf8_percent_encode;
use tower::ServiceExt;
use tower_http::{
    catch_panic::CatchPanicLayer, services::ServeFile, set_header::SetResponseHeaderLayer,
    trace::TraceLayer,
};
use tracing_subscriber::EnvFilter;

use clock::{Clock, SystemClock};
use http::{
    access::{Access, LibPath, Policy, Principal, Routes},
    reply::{AppError, blocking},
};
use index::ScanRules;
use library::{Kind, Library};
use mediaid::{
    store::IdStore,
    worker::{FsHasher, IdPass, MediaIds},
};
use meta::model::Picture;
use meta::{
    api::ApiState,
    edit::MetaStore,
    records::MetaState,
    worker::{FsReader, MetaPass, MetadataWorker},
};
use settings::Settings;
use similarity::{store::FeatureStore, worker::Features};
use tasks::{
    TaskRegistry,
    library::{RescanTask, ScanTask, WatcherTask},
};
use thumbs::Thumbs;

/// `RUST_LOG` when unset: this app and its own crates.
const DEFAULT_LOG: &str = "lewdex=info,vaultauth=info,statedir=info";

/// How often the status panel's event stream looks for changes.
const STATUS_POLL: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Clone)]
struct AppState {
    lib: Arc<Library>,
    thumbs: Arc<Thumbs>,
    meta: Arc<MetaStore>,
    /// The background metadata pass (the status panel's "metadata" task).
    metadata: Arc<MetadataWorker>,
    /// Content-based media IDs and the pass that computes them.
    media_ids: Arc<MediaIds>,
    /// mediasig signatures by content ID and the pass that extracts them.
    features: Arc<Features>,
    /// Likes, dislikes, orgasm logs, watch history and preferences, per
    /// user.
    user_data: Arc<userdata::http::UserData>,
    clock: Arc<dyn Clock>,
    policy: Policy,
    /// Host names accepted besides IP literals and `localhost`.
    hosts: security::AllowedHosts,
    /// "Generate all thumbnails" in the status panel.
    backfill: Arc<thumb_jobs::Backfill>,
    /// Accounts, login and sessions.
    auth: vaultauth::Auth,
    /// Request and bandwidth limits for guests.
    limiter: Arc<limits::Limiter>,
    /// Who may see each section.
    sections: Arc<sections::Sections>,
    /// More like this and For you.
    recommend: Arc<recommend::Recommender>,
    /// Where admins' deletions go (#214); `None` while `EDITING` is off.
    trash: Option<Arc<trash::Trash>>,
}

/// The whole app, built from its settings: what `main` serves and what the
/// route tests drive.
struct App {
    state: AppState,
    registry: Arc<TaskRegistry>,
    search: Arc<search::live::SearchService>,
    /// Held for the whole run: its lock stops a second server from using
    /// the same directory.
    _state_dir: statedir::StateDir,
}

impl App {
    /// Opens every store and starts every background pass. Spawns nothing
    /// on the async runtime; [`App::spawn_upkeep`] does. Blocking.
    fn open(settings: &Settings) -> std::io::Result<App> {
        let Settings {
            media_root,
            cache_dir,
            state_dir: state_path,
            ..
        } = settings;
        tracing::info!(media_root = %media_root.display(), cache_dir = %cache_dir.display(), state_dir = %state_path.display(), embedded_thumbs = settings.embedded_thumbs, sidecar_stills = settings.sidecar_stills, "starting Lewdex");
        ffmpeg::log_tools();
        // Before anything writes there.
        remove_crash_leftovers(cache_dir)?;
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let stager = if settings.reflink {
            meta::stage::Stager::new()
        } else {
            meta::stage::Stager::copy_only()
        };
        // The metadata store loads before the library's first scan, so date
        // added is known as soon as there is anything to sort.
        let meta = Arc::new(MetaStore::new(cache_dir, Arc::clone(&clock))?.with_stager(stager));
        // The sections, before the first scan: it only walks them.
        std::fs::create_dir_all(media_root)?;
        let defs = sections::defs::Defs::read(media_root).inspect_err(
            |error| tracing::error!(%error, path = %media_root.display(), "cannot list the media root"),
        )?;
        if defs.iter().next().is_none() {
            tracing::warn!(path = %media_root.display(), "no sections: the library is empty until a folder has a section.toml (see the README)");
        }
        let mut roots = vec![media_root.clone()];
        roots.extend(defs.iter().map(|s| media_root.join(&s.dir)));
        meta.check_temp_dir(&roots);
        sections::defs::install(defs);
        let lib = Arc::new(Library::with_metadata(
            media_root.clone(),
            &clock,
            meta.cache(),
            ScanRules {
                video_stills: settings.sidecar_stills,
            },
        )?);
        // Deleting writes to the media like editing does, so it follows
        // `EDITING`; a read-only library needs no trash.
        let trash = if settings.editing {
            Some(Arc::new(trash::Trash::open(
                lib.root(),
                &settings.trash_dir,
            )?))
        } else {
            None
        };
        // Opened once the cache and media directories exist, so the overlap
        // check sees them.
        let state_dir = open_state_dir(state_path, &[cache_dir, media_root])?;
        remove_crash_leftovers(state_dir.path())?;
        let auth = vaultauth::Auth::open(&state_dir, settings.auth.clone(), Arc::new(views::page))
            .inspect_err(|error| tracing::error!(%error, "cannot open the account store"))?;
        // A section seen for the first time gets NEW_SECTION_VISIBILITY.
        let known: Vec<&str> = sections::defs::defs()
            .iter()
            .map(|s| s.dir.as_str())
            .collect();
        let sections =
            sections::Sections::open(state_dir.clone(), settings.new_sections, &known)
                .inspect_err(|error| tracing::error!(%error, "cannot open the section settings"))?;
        let metadata = Arc::new(MetadataWorker::start(
            Arc::new(MetaPass::new(Arc::clone(meta.cache()), Arc::new(FsReader))),
            1,
            lib.root().to_owned(),
            Arc::clone(&clock),
        )?);
        let thumbs = Arc::new(Thumbs::with_jobs(
            cache_dir.join("thumbs"),
            settings.embedded_thumbs,
            settings.thumb_jobs,
            settings.preview_jobs,
            settings.guest_thumb_jobs,
            settings.thumb_sizes,
        )?);
        let id_store = Arc::new(IdStore::open(cache_dir)?);
        let features = Arc::new(start_features(
            cache_dir,
            &id_store,
            lib.root(),
            &thumbs,
            settings.simfeat_jobs,
            Arc::clone(&clock),
        )?);
        let media_ids = Arc::new(MediaIds::start(
            Arc::new(IdPass::new(
                id_store,
                Arc::new(FsHasher),
                vec![
                    Arc::<Library>::clone(&lib),
                    Arc::<Features>::clone(&features),
                ],
            )),
            1,
            lib.root().to_owned(),
            Arc::clone(&clock),
        )?);
        lib.mirror_stores(meta.cache(), media_ids.pass().store())?;
        metadata.follow(lib.index())?;
        media_ids.follow(lib.index())?;
        features.follow(lib.index())?;
        let user_data = open_user_data(&state_dir, settings.rating_min_votes, settings.resume)?;
        // A removed account takes its votes and its log with it.
        auth.on_account_removed({
            let data = Arc::clone(&user_data);
            move |id| data.forget(id)
        });
        // Preferences (#52) go on the account page.
        auth.account_section({
            let data = Arc::clone(&user_data);
            move |id| userdata::http::prefs_section(&data, id)
        });
        let recommender = Arc::new(recommend::Recommender::new(
            settings.recommend,
            Arc::<similarity::store::FeatureStore>::clone(features.pass().store()),
        ));
        lib.index().follow("recommender", &recommender)?;
        let policy = Policy {
            editing: settings.editing,
        };
        tracing::info!(editing = policy.editing, "metadata editing (admins only)");
        tracing::info!(hosts = ?settings.allowed_hosts, "host names allowed besides IP addresses and localhost");
        let state = AppState {
            recommend: recommender,
            backfill: thumb_jobs::backfill(Arc::clone(&clock), &lib, &meta, &thumbs)?,
            lib,
            thumbs,
            meta,
            metadata,
            media_ids,
            features,
            user_data,
            clock: Arc::clone(&clock),
            policy,
            hosts: settings.allowed_hosts.clone(),
            auth,
            limiter: Arc::new(limits::Limiter::new(
                settings.limits.clone(),
                Arc::new(clock::TokioTicker::new()),
            )),
            sections,
            trash,
        };
        state.limiter.log();
        let search = Arc::new(search::live::SearchService::new(clock));
        state.lib.index().follow("search-index", &search)?;
        let registry = Arc::new(task_registry(&state, &search));
        Ok(App {
            state,
            registry,
            search,
            _state_dir: state_dir,
        })
    }

    /// Every route, with the security layers.
    fn router(&self) -> Router {
        router(
            self.state.clone(),
            Arc::clone(&self.registry),
            Arc::clone(&self.search),
        )
    }

    /// The periodic jobs: limiter pruning, the status stream, the cache
    /// janitor.
    fn spawn_upkeep(&self) {
        tokio::spawn(Arc::clone(&self.state.limiter).prune_every(limits::PRUNE_EVERY));
        tokio::spawn(Arc::clone(&self.registry).publish_while_watched(STATUS_POLL));
        tokio::spawn(prune_caches(self.state.clone()));
    }
}

fn main() -> std::process::ExitCode {
    use clap::Parser;
    let result = match cli::Cli::parse().command {
        None | Some(cli::Command::Serve) => serve(),
        Some(cli::Command::CreateAdmin {
            username,
            password_stdin,
        }) => cli::create_admin(&username, password_stdin),
        Some(cli::Command::Settings) => cli::print_settings(&mut std::io::stdout().lock())
            // `lewdex settings | head`
            .or_else(|e| match e.kind() {
                std::io::ErrorKind::BrokenPipe => Ok(()),
                _ => Err(e),
            }),
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn serve() -> std::io::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG)),
        )
        .init();
    log_panics();

    let settings = Settings::from_vars(&settings::Vars::env()).inspect_err(|error| {
        tracing::error!(%error, "invalid setting");
    })?;
    let app = App::open(&settings)?;
    app.spawn_upkeep();
    let router = app.router();
    let bind = &settings.bind;
    let listener = tokio::net::TcpListener::bind(bind).await.map_err(|e| {
        tracing::error!(address = %bind, error = %e, "failed to bind listener");
        e
    })?;
    tracing::info!("listening on http://{bind}");
    if let Some(token) = app.state.auth.bootstrap_token() {
        // Logged at `error` so no RUST_LOG setting short of `off` hides it.
        tracing::error!(
            "no accounts yet: to create the first admin, open http://{}/setup/{token} on this machine (not through a proxy), or stop the server and run `lewdex create-admin <username>`",
            local_address(bind)
        );
    }
    server::serve(
        listener,
        router,
        server::signal(),
        server::Limits::default(),
    )
    .await;
    // Whatever the background pass read since its last write.
    let meta = Arc::clone(&app.state.meta);
    let ids = Arc::clone(&app.state.media_ids);
    let written = blocking(move || {
        [
            ("metadata", meta.cache().flush()),
            ("media ID", ids.pass().store().flush()),
        ]
    })
    .await;
    for (store, result) in written.into_iter().flatten() {
        match result {
            Ok(Some(bytes)) => tracing::info!(store, bytes, "store written"),
            Ok(None) => {}
            Err(error) => tracing::error!(store, %error, "cannot write the store on shutdown"),
        }
    }
    drop(app);
    tracing::info!("stopped");
    Ok(())
}

/// `BIND` as a browser on this machine would reach it: a wildcard address
/// becomes `localhost`.
fn local_address(bind: &str) -> String {
    match bind.parse::<std::net::SocketAddr>() {
        Ok(a) if a.ip().is_unspecified() => format!("localhost:{}", a.port()),
        _ => bind.to_owned(),
    }
}

/// Also sends every panic, on any thread, through tracing. The hook that was
/// installed before still runs after it, so stderr output and backtraces are
/// as before, and what a panic does is unchanged: a task's panic is still
/// caught by tokio, a thread's still ends the thread.
fn log_panics() {
    std::panic::set_hook(logging_then(std::panic::take_hook()));
}

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// A hook that logs the panic through tracing, then runs `previous`, so the
/// default message on stderr and RUST_BACKTRACE output are unchanged.
fn logging_then(previous: PanicHook) -> PanicHook {
    Box::new(move |info| {
        let thread = std::thread::current();
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("(no message)");
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_default();
        tracing::error!(
            thread = thread.name().unwrap_or("unnamed"),
            location,
            "panicked: {message}"
        );
        previous(info);
    })
}

async fn make_thumbnail(
    app: &AppState,
    src: thumb_jobs::Source,
    by: thumbs::Requester,
) -> Option<PathBuf> {
    thumb_jobs::make(&app.thumbs, &app.meta, src, by).await
}

/// Every route, with the security layers.
fn router(
    state: AppState,
    registry: Arc<TaskRegistry>,
    search: Arc<search::live::SearchService>,
) -> Router {
    let api = meta::api::routes(ApiState {
        lib: Arc::clone(&state.lib),
        store: Arc::clone(&state.meta),
        policy: state.policy.clone(),
        thumbs: Arc::clone(&state.thumbs),
    });
    let status_api = tasks::api::routes(tasks::api::TasksState { registry });
    let hosts = state.hosts.clone();
    let auth = state.auth.clone();
    let access = Access {
        users: auth.users().clone(),
        links: auth.media_links().clone(),
        sections: Arc::clone(&state.sections),
    };
    let limiter = Arc::clone(&state.limiter);
    let user_data = Arc::clone(&state.user_data);
    let section_admin = sections::routes(Arc::clone(&state.sections));
    let user_routes = userdata::http::routes(
        userdata::http::UserState {
            lib: Arc::clone(&state.lib),
            ids: Arc::clone(&state.media_ids),
            data: Arc::clone(&state.user_data),
            clock: Arc::clone(&state.clock),
        },
        access.clone(),
    );
    let trash_routes = match &state.trash {
        Some(trash) => trash::routes(trash::TrashState {
            trash: Arc::clone(trash),
            lib: Arc::clone(&state.lib),
            ids: Arc::clone(&state.media_ids),
            data: Arc::clone(&state.user_data),
            clock: Arc::clone(&state.clock),
        }),
        None => trash::routes_off(),
    };
    let json_api = api::routes(state.clone(), Arc::clone(&search));
    let own = Routes {
        public: Router::new()
            .route("/robots.txt", get(robots_txt))
            .merge(http::assets::router())
            .merge(auth.routes()),
        pages: Router::new()
            .route("/", get(home))
            .route(
                "/for-you/videos",
                get(|app, who, q| for_you_kind(app, who, Kind::Video, q)),
            )
            .route(
                "/for-you/photos",
                get(|app, who, q| for_you_kind(app, who, Kind::Photo, q)),
            )
            .route("/{section}", get(browse))
            .route("/{section}/{*path}", get(browse))
            .route("/view/{*path}", get(view))
            .route("/download/{*path}", get(download))
            .route("/share/{*path}", get(share))
            .route("/layout", post(set_layout))
            .with_state(state.clone()),
        media: Router::new()
            .route("/file/{*path}", get(file))
            .route(
                "/thumb/{*path}",
                get(|app, rel, req| thumbnail(app, rel, req, Picture::Still)),
            )
            // Animated WebP grid thumbnail of a video; its first frame is the
            // static image.
            .route(
                "/preview/{*path}",
                get(|app, rel, req| thumbnail(app, rel, req, Picture::Animated)),
            )
            .with_state(state),
        ..Routes::default()
    };
    let app = own
        .merge(api)
        .merge(json_api)
        .merge(status_api)
        .merge(user_routes)
        .merge(search::http::routes(search, user_data))
        .merge(section_admin)
        .merge(trash_routes)
        .build(access.clone())
        .fallback(|| async { (StatusCode::NOT_FOUND, views::not_found()) })
        // Every request gets its principal, the login pages' included; it
        // reads the identity, so the auth layers wrap it.
        .layer(middleware::from_fn_with_state(
            access,
            http::access::principal,
        ))
        // Counted before anything is answered (a stranger's redirect to
        // the login page too), after the auth layers know who is asking.
        .layer(middleware::from_fn_with_state(
            Arc::clone(&limiter),
            limits::guard,
        ));
    let app = auth
        .wrap(app)
        // The real client, for the limits and for vaultauth.
        .layer(middleware::from_fn_with_state(limiter, limits::identify))
        .layer(security::cors())
        .layer(middleware::from_fn_with_state(hosts, security::host_guard));
    security::RESPONSE_HEADERS
        .into_iter()
        .fold(app, |app, (name, value)| {
            app.layer(SetResponseHeaderLayer::overriding(name, value))
        })
        // A handler that panics answers 500 instead of dropping the
        // connection; the panic hook has logged it.
        .layer(CatchPanicLayer::new())
        // A span per request (method and path), so everything logged while
        // handling it says which request it was for; each response is
        // logged with its latency, at `warn` for server errors.
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|req: &Request| {
                    tracing::info_span!("request", method = %req.method(), path = %logged_path(req.uri().path()))
                })
                .on_request(())
                .on_response(
                    |resp: &Response, latency: std::time::Duration, _: &tracing::Span| {
                        let (status, latency_ms) = (resp.status().as_u16(), latency.as_millis());
                        if resp.status().is_server_error() {
                            tracing::warn!(status, latency_ms, "request failed");
                        } else {
                            tracing::debug!(status, latency_ms, "request");
                        }
                    },
                )
                .on_body_chunk(())
                .on_eos(())
                .on_failure(())
        )
}

/// `path` as the request span logs it: everything after `/pass/` or
/// `/setup/` is a secret (a setup token, or a guest pass in the old link
/// form), so it becomes `…`.
fn logged_path(path: &str) -> &str {
    [("/pass/", "/pass/…"), ("/setup/", "/setup/…")]
        .into_iter()
        .find(|(prefix, _)| path.starts_with(prefix))
        .map_or(path, |(_, redacted)| redacted)
}

/// Every background task, in the order the status panel lists them.
fn task_registry(app: &AppState, search: &Arc<search::live::SearchService>) -> TaskRegistry {
    let index = app.lib.tasks();
    let mut registry = TaskRegistry::new();
    registry.register(Arc::<ScanTask>::clone(&index.scan));
    registry.register(Arc::<WatcherTask>::clone(&index.watcher));
    registry.register(app.thumbs.queue());
    registry.register(Arc::<thumb_jobs::Backfill>::clone(&app.backfill));
    registry.register(Arc::<RescanTask>::clone(&index.rescan));
    registry.register(Arc::<MetadataWorker>::clone(&app.metadata));
    registry.register(Arc::<MediaIds>::clone(&app.media_ids));
    registry.register(Arc::<Features>::clone(&app.features));
    registry.register(Arc::<search::live::SearchService>::clone(search));
    registry
}

/// Runs the cache janitor now (the index is already scanned) and then hourly.
async fn prune_caches(app: AppState) {
    let mut every = tokio::time::interval(janitor::EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let (lib, thumbs, meta) = (
            Arc::clone(&app.lib),
            Arc::clone(&app.thumbs),
            Arc::clone(&app.meta),
        );
        // A panic is logged by the hook; the next round tries again.
        let _ = blocking(move || janitor::run(&lib, &thumbs, &meta)).await;
    }
}

/// The one sweep of temporary files a crash left in `dir` (`CACHE_DIR` or
/// `STATE_DIR`): every write there makes its temporary files with
/// [`vaultfile::TEMP_PREFIX`], and none has started yet.
fn remove_crash_leftovers(dir: &FsPath) -> std::io::Result<()> {
    let files = vaultfile::remove_temps(dir).inspect_err(|error| {
        tracing::error!(dir = %dir.display(), %error, "cannot remove leftover temporary files");
    })?;
    if files > 0 {
        tracing::info!(dir = %dir.display(), files, "removed temporary files a crash left behind");
    }
    Ok(())
}

/// Opens `STATE_DIR`, refusing one that is, contains or sits inside any of
/// `others` (`CACHE_DIR`, `MEDIA_ROOT`): the janitor deletes whatever in the
/// cache isn't derived from the library, and the library scans what is under
/// the media root.
fn open_state_dir(path: &FsPath, others: &[&FsPath]) -> std::io::Result<statedir::StateDir> {
    let state = statedir::StateDir::open(path).inspect_err(|error| {
        tracing::error!(path = %path.display(), %error, "cannot open STATE_DIR");
    })?;
    let own = std::fs::canonicalize(path)?;
    for other in others {
        // Not created yet: it can't contain anything.
        let Ok(other) = std::fs::canonicalize(other) else {
            continue;
        };
        if own.starts_with(&other) || other.starts_with(&own) {
            let message = format!(
                "STATE_DIR {} overlaps {}; it must be a directory of its own",
                own.display(),
                other.display()
            );
            tracing::error!("{message}");
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                message,
            ));
        }
    }
    Ok(state)
}

/// Ratings, orgasm logs, watch history and preferences, in
/// `STATE_DIR/users`. Blocking (it reads every
/// user's votes to build the totals).
fn open_user_data(
    state_dir: &statedir::StateDir,
    min_votes: u32,
    resume: userdata::history::Bounds,
) -> std::io::Result<Arc<userdata::http::UserData>> {
    let users = state_dir.subdir(userdata::USERS)?;
    Ok(Arc::new(userdata::http::UserData {
        ratings: userdata::ratings::Ratings::open(users.clone(), min_votes)?,
        log: userdata::orgasms::OrgasmLog::new(users.clone()),
        history: userdata::history::History::new(users.clone(), resume),
        prefs: userdata::prefs::PrefStore::open(users)?,
    }))
}

/// Opens the feature store and starts the "Similarity features" pass, which
/// shares the still-thumbnail ffmpeg slots at background priority and holds
/// at most `SIMFEAT_JOBS` (default 1) of them. Blocking: it may fold the
/// feature log into its snapshot.
fn start_features(
    cache_dir: &FsPath,
    ids: &Arc<IdStore>,
    root: &FsPath,
    thumbs: &Thumbs,
    jobs: usize,
    clock: Arc<dyn Clock>,
) -> std::io::Result<Features> {
    let live = Arc::clone(ids);
    let store = FeatureStore::open(
        cache_dir,
        Arc::new(move |id| live.contains_id(id)),
        // An empty ID store (first start, or its own version bump) would
        // look like a library with nothing in it.
        ids.len() > 0,
        clock.now(),
    )?;
    let pass = similarity::worker::FeaturePass::new(
        Arc::new(store),
        Arc::clone(ids),
        Arc::new(similarity::extract::Ffmpeg::new(
            cache_dir.join("features-scratch"),
        )?),
        thumbs.still_slots(),
        Arc::clone(&clock),
        similarity::worker::stat_file(),
    );
    Features::start(Arc::new(pass), jobs, root.to_owned(), clock)
}

// ---------------------------------------------------------------- pages

/// Which part of a For you list a page shows.
type PickRange<'a> = dyn Fn(&recommend::Ranked) -> std::ops::Range<usize> + 'a;

/// For you as `identity` sees it, for one kind: their own ranking, or the
/// newest files. With `explain`, also the `REC_DEBUG` reasons for the
/// files in the range of the list it picks (for admins, see
/// [`debug_for`]). Blocking (it may read the user's log).
fn for_you_list(
    app: &AppState,
    identity: &vaultauth::Identity,
    visible: Option<&[String]>,
    kind: Kind,
    explain: Option<&PickRange<'_>>,
) -> (Arc<recommend::Ranked>, Option<recommend::Reasons>) {
    let user = identity
        .user_id()
        .and_then(|u| userdata::UserKey::new(u.as_str()));
    let now = app.clock.now();
    let Some(user) = user else {
        return (app.recommend.for_you(None, kind, visible, now), None);
    };
    let data = &app.user_data;
    let signals = || data.signals(&user);
    let viewer = recommend::Viewer {
        user: user.as_str(),
        revision: data.revision(&user),
        signals: &signals,
    };
    let ranked = app.recommend.for_you(Some(&viewer), kind, visible, now);
    let reasons = explain.filter(|_| !ranked.newest).map(|pick| {
        let range = pick(&ranked);
        let end = range.end.min(ranked.files.len());
        let files = ranked.files.get(range.start.min(end)..end).unwrap_or(&[]);
        app.recommend.explain_for_you(&viewer, kind, files, now)
    });
    (ranked, reasons)
}

/// Whether `identity` gets `REC_DEBUG` reasons: only admins, only when it
/// is on.
fn debug_for(app: &AppState, identity: &vaultauth::Identity) -> bool {
    app.recommend.debug() && identity.is_admin()
}

/// The catalogue entries of `rels`, in order; files gone since the list was
/// built are left out.
fn entries_of(lib: &Library, rels: &[Arc<str>]) -> Vec<library::FileEntry> {
    lib.index().with_files(|t| {
        rels.iter()
            .filter_map(|r| Some(t.get(t.id_of(r)?)?.entry()))
            .collect()
    })
}

async fn home(State(app): State<AppState>, who: Principal) -> Result<Response, AppError> {
    let visible = who.visible_sections();
    let open = !who.sections().is_empty();
    let identity = who.identity().clone();
    let (lists, history) = blocking(move || {
        let first_page = |_: &recommend::Ranked| 0..recommend::foryou::PAGE;
        let explain: Option<&PickRange<'_>> = debug_for(&app, &identity).then_some(&first_page);
        let lists = [Kind::Video, Kind::Photo].map(|kind| {
            let (ranked, reasons) =
                for_you_list(&app, &identity, visible.as_deref(), kind, explain);
            let shown = ranked.files.len().min(recommend::foryou::PAGE);
            let files = entries_of(&app.lib, &ranked.files[..shown]);
            (
                kind,
                files,
                ranked.newest,
                ranked.files.len() > shown,
                reasons,
            )
        });
        (lists, app.user_data.history_of(&who))
    })
    .await?;
    let sections: Vec<views::ForYou<'_>> = lists
        .iter()
        .filter(|(_, files, ..)| !files.is_empty())
        .map(|(kind, files, newest, more, reasons)| views::ForYou {
            kind: *kind,
            files,
            newest: *newest,
            more: *more,
            reasons: reasons.as_ref(),
            history: &history,
        })
        .collect();
    Ok(views::home(&sections, open).into_response())
}

/// `after` is `<list token>.<offset>`: where the last page ended, in which
/// list. Anything unreadable is the first page.
fn parse_for_you(query: Option<&str>) -> (Option<(u64, usize)>, bool) {
    let (mut after, mut partial) = (None, false);
    for (key, value) in form_urlencoded::parse(query.unwrap_or("").as_bytes()) {
        match &*key {
            "after" => {
                after = value
                    .split_once('.')
                    .and_then(|(t, o)| Some((t.parse().ok()?, o.parse().ok()?)));
            }
            "partial" => partial = value == "1",
            _ => {}
        }
    }
    (after, partial)
}

async fn for_you_kind(
    State(app): State<AppState>,
    who: Principal,
    kind: Kind,
    RawQuery(query): RawQuery,
) -> Result<Response, AppError> {
    let (after, partial) = parse_for_you(query.as_deref());
    let visible = who.visible_sections();
    let identity = who.identity().clone();
    let lib = Arc::clone(&app.lib);
    let data = Arc::clone(&app.user_data);
    let (ranked, start, restarted, reasons) = blocking(move || {
        let page_start = |ranked: &recommend::Ranked| match after {
            Some((token, offset)) if token == ranked.token => {
                (offset.min(ranked.files.len()), false)
            }
            Some(_) => (0, true),
            None => (0, false),
        };
        let this_page = |ranked: &recommend::Ranked| {
            let start = page_start(ranked).0;
            start..start + recommend::foryou::PAGE
        };
        let explain: Option<&PickRange<'_>> = debug_for(&app, &identity).then_some(&this_page);
        let (ranked, reasons) = for_you_list(&app, &identity, visible.as_deref(), kind, explain);
        let (start, restarted) = page_start(&ranked);
        (ranked, start, restarted, reasons)
    })
    .await?;
    if partial && restarted {
        return Ok(views::for_you_restart(kind).into_response());
    }
    let end = (start + recommend::foryou::PAGE).min(ranked.files.len());
    let (files, history) = blocking({
        let ranked = Arc::clone(&ranked);
        move || {
            (
                entries_of(&lib, &ranked.files[start..end]),
                data.history_of(&who),
            )
        }
    })
    .await?;
    let page = views::ForYouPage {
        section: views::ForYou {
            kind,
            files: &files,
            newest: ranked.newest,
            more: end < ranked.files.len(),
            reasons: reasons.as_ref(),
            history: &history,
        },
        next: (end < ranked.files.len()).then(|| format!("{}.{end}", ranked.token)),
        restarted,
    };
    Ok(if partial {
        views::for_you_items(&page).into_response()
    } else {
        views::for_you_page(&page).into_response()
    })
}

#[derive(serde::Deserialize)]
struct LayoutForm {
    layout: String,
    back: Option<String>,
}

/// The grid/masonry switch (#189, `views::layout_toggle`): keeps the choice
/// in a cookie for a year (the grid, the default, by dropping it) and goes
/// back to the page. `http::access::principal` reads it.
async fn set_layout(Form(form): Form<LayoutForm>) -> Response {
    let cookie = if form.layout == "masonry" {
        "layout=masonry; Path=/; Max-Age=31536000; SameSite=Lax; HttpOnly"
    } else {
        "layout=; Path=/; Max-Age=0; SameSite=Lax; HttpOnly"
    };
    let back = vaultauth::safe_next(form.back.as_deref());
    (
        [(header::SET_COOKIE, HeaderValue::from_static(cookie))],
        Redirect::to(&back),
    )
        .into_response()
}

async fn robots_txt() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        security::ROBOTS_TXT,
    )
}

/// Browse settings from a raw query string. Unknown or repeated values fall
/// back to the defaults (the last occurrence wins); only a malformed or
/// foreign cursor is an error.
fn parse_browse(
    query: Option<&str>,
) -> Result<(views::BrowseQuery, Option<index::Position>, bool), index::BadCursor> {
    let (mut sort, mut dir, mut folders, mut kind, mut after, mut partial) =
        (None, None, None, None, None, false);
    for (key, value) in form_urlencoded::parse(query.unwrap_or("").as_bytes()) {
        match &*key {
            "sort" => sort = value.parse::<index::SortBy>().ok(),
            "dir" => dir = value.parse().ok(),
            "folders" => folders = value.parse().ok(),
            "kind" => kind = value.parse().ok(),
            "after" if !value.is_empty() => after = Some(value),
            "partial" => partial = value == "1",
            _ => {}
        }
    }
    // Relevance needs a query, and only search sorts by duration.
    let sort = sort
        .filter(|s| index::SortBy::BROWSE.contains(s))
        .unwrap_or_default();
    let order = index::Order {
        sort,
        dir: dir.unwrap_or_else(|| sort.default_direction()),
        folders: folders.unwrap_or_default(),
    };
    let after = after
        .map(|c| index::Cursor::decode(&c, order).map(|c| c.position))
        .transpose()?;
    Ok((views::BrowseQuery { order, kind }, after, partial))
}

/// A section (`/{section}`) or a folder in one (`/{section}/{*path}`).
async fn browse(
    State(app): State<AppState>,
    who: Principal,
    LibPath(rel): LibPath,
    RawQuery(query): RawQuery,
) -> Result<Response, AppError> {
    let Ok((browse, after, partial)) = parse_browse(query.as_deref()) else {
        tracing::debug!(path = %rel, "rejected browse cursor");
        return Err(AppError::bad_request("Invalid or outdated page link."));
    };
    let lib = Arc::clone(&app.lib);
    let r = rel.clone();
    let request = index::PageRequest {
        order: browse.order,
        kind: browse.kind,
        after,
        limit: views::PAGE_SIZE,
    };
    let data = Arc::clone(&app.user_data);
    let found = blocking(move || Some((lib.page(&r, &request)?, data.history_of(&who)))).await?;
    let Some((page, history)) = found else {
        tracing::debug!(path = %rel, "browse directory unavailable");
        return Err(AppError::not_found());
    };
    tracing::debug!(path = %rel, ?browse, partial, shown = page.items.len(), more = page.next.is_some(), "directory listed");
    let view = views::Browse {
        rel: &rel,
        page: &page,
        query: browse,
        history: &history,
    };
    Ok(if partial {
        views::browse_items(&view).into_response()
    } else {
        views::browse(&view).into_response()
    })
}

async fn view(
    State(app): State<AppState>,
    who: Principal,
    LibPath(rel): LibPath,
) -> Result<Response, AppError> {
    let lib = Arc::clone(&app.lib);
    let rec = Arc::clone(&app.recommend);
    let visible = who.visible_sections();
    let r = rel.clone();
    let debug = debug_for(&app, who.identity());
    let data = Arc::clone(&app.user_data);
    let viewer = who.clone();
    let found = blocking(move || {
        let (path, kind, stamp) = lib.media_file(&r)?;
        let (related, reasons) = related(&lib, &rec, &r, kind, visible.as_deref(), debug);
        let history = data.history_of(&viewer);
        Some((
            path,
            kind,
            stamp.size,
            Some(stamp),
            related,
            reasons,
            history,
        ))
    })
    .await?;
    let Some((path, kind, size, stamp, related, reasons, history)) = found else {
        tracing::debug!(path = %rel, "media view unavailable");
        return Err(AppError::not_found());
    };

    // Metadata comes only from the background pass. A file it hasn't caught
    // up with is shown as pending, and moved to the front of its queue.
    let key = rel.as_str();
    let (state, etag) = app.meta.lookup(key, stamp);
    if state == MetaState::Pending {
        app.metadata.seen(pass::File {
            rel: key.to_owned(),
            path,
        });
    }
    let item_meta = match &state {
        MetaState::Ready(s) => views::ItemMeta::Ready {
            snapshot: s,
            etag: &etag,
        },
        MetaState::Pending => views::ItemMeta::Pending,
        MetaState::Unreadable(e) => views::ItemMeta::Unreadable(e),
        MetaState::Unsupported => views::ItemMeta::Unsupported,
    };

    // Totals and the rating and log buttons (#48, #49, #64), and what the
    // player reports and where it starts (#52). A file the hashing pass
    // hasn't reached yet goes to the front of its queue.
    let user_bar = {
        let id = app.media_ids.pass().store().id_of(key, stamp);
        if id.is_none() {
            app.media_ids.seen(pass::File {
                rel: key.to_owned(),
                path: app.lib.safe_join(key).unwrap_or_default(),
            });
        }
        let data = Arc::clone(&app.user_data);
        let viewer = who.clone();
        let playback = match kind {
            Kind::Video => blocking(move || userdata::http::playback(&data, &viewer, id)).await?,
            Kind::Photo => userdata::http::Playback::default(),
        };
        let state = userdata::http::UserState {
            lib: Arc::clone(&app.lib),
            ids: Arc::clone(&app.media_ids),
            data: Arc::clone(&app.user_data),
            clock: Arc::clone(&app.clock),
        };
        userdata::http::bar(&state, &who, key, kind, id, playback)
    };

    tracing::debug!(path = %rel, ?kind, size, "media view resolved");
    let name = rel.rsplit('/').next().unwrap_or(&rel);

    Ok(views::item(&views::Item {
        rel: &rel,
        name,
        kind,
        size,
        related: &related,
        reasons: reasons.as_ref(),
        history: &history,
        editable: who.can_edit(&app.policy) && matches!(state, MetaState::Ready(_)),
        deletable: app.trash.is_some() && who.identity().is_admin(),
        sidecar: kind == Kind::Video && app.lib.index().still_of(&rel).is_some(),
        meta: item_meta,
        user_bar,
    })
    .into_response())
}

/// "More like this" for the file at `key`: recommendations from the
/// sections the viewer may see, topped up with the files of the same kind
/// after it in its own folder (which the viewer can see, being on this
/// page) until there are [`recommend::MORE_LIKE_THIS`]. With `explain`,
/// also the picks' `REC_DEBUG` reasons.
fn related(
    lib: &Library,
    rec: &recommend::Recommender,
    key: &str,
    kind: Kind,
    visible: Option<&[String]>,
    explain: bool,
) -> (Vec<library::FileEntry>, Option<recommend::Reasons>) {
    let picks = rec.more_like_this(key, visible);
    let reasons = explain.then(|| rec.explain_like(key, &picks));
    let mut out = entries_of(lib, &picks);
    let want = recommend::MORE_LIKE_THIS.saturating_sub(out.len());
    if want > 0 {
        let fill = lib
            .siblings(key, recommend::MORE_LIKE_THIS)
            .unwrap_or_default()
            .into_iter()
            .filter(|f| f.kind == kind && !picks.iter().any(|p| **p == *f.rel))
            .take(want);
        out.extend(fill);
    }
    (out, reasons)
}

/// Mints a signed link to one file for the logged-in user (#44). Minting
/// stores nothing, so a plain `GET` is safe: a page that tricks a user into
/// opening this can't read the answer.
async fn share(
    State(app): State<AppState>,
    who: Principal,
    LibPath(rel): LibPath,
) -> Result<Response, AppError> {
    let Some(user) = who.identity().user_id() else {
        // Guests can't share: the page doesn't exist for them.
        return Err(AppError::not_found());
    };
    let lib = Arc::clone(&app.lib);
    let r = rel.clone();
    if !blocking(move || lib.media_file(&r).is_some()).await? {
        return Err(AppError::not_found());
    }
    let key = rel.as_str();
    let links = app.auth.media_links();
    let minted = links.mint(key, user);
    let link = format!("{}?{}", views::url("/file", key), minted.query);
    tracing::debug!(user = %user, "signed media link minted");
    let name = key.rsplit('/').next().unwrap_or(key);
    let days = links.ttl().as_secs().div_ceil(86_400);
    Ok((
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        views::share(key, name, &link, days),
    )
        .into_response())
}

// ---------------------------------------------------------------- files

/// Serves one file with Range / conditional-request support (seekable video).
/// `Cache-Control` for media files. Browsers still cache them; `private`
/// only forbids shared caches (a proxy or CDN in front of the server) from
/// storing them, so a response one visitor was allowed to see is never
/// handed to another who isn't, once access depends on who is asking.
const PRIVATE: HeaderValue = HeaderValue::from_static("private");

async fn serve_path(path: &FsPath, req: Request) -> Response {
    match ServeFile::new(path).oneshot(req).await {
        Ok(resp) => {
            if resp.status().is_server_error() {
                tracing::warn!(path = %path.display(), status = %resp.status(), "file serving failed");
            }
            resp.map(Body::new)
        }
        Err(never) => match never {},
    }
}

async fn file(
    State(app): State<AppState>,
    LibPath(rel): LibPath,
    req: Request,
) -> Result<Response, AppError> {
    let lib = Arc::clone(&app.lib);
    let r = rel.clone();
    let Some((path, kind, _)) = blocking(move || lib.media_file(&r)).await? else {
        tracing::debug!(path = %rel, "requested media file unavailable");
        return Err(AppError::not_found());
    };
    let paced = limits::Paced::of(&req);
    let mut resp = serve_path(&path, req).await;
    resp.headers_mut().insert(header::CACHE_CONTROL, PRIVATE);
    Ok(pace(&app, paced, &rel, kind, resp))
}

/// Paces a file response for a limited client, at the file's own bit rate
/// when the metadata pass knows it.
fn pace(
    app: &AppState,
    paced: Option<limits::Paced>,
    rel: &str,
    kind: Kind,
    resp: Response,
) -> Response {
    let Some(paced) = paced else {
        return resp;
    };
    let bit_rate = match (kind, app.meta.lookup(rel, None)) {
        (Kind::Video, (MetaState::Ready(snapshot), _)) => snapshot.info.average_bit_rate(),
        _ => None,
    };
    paced.file(resp, bit_rate)
}

async fn download(
    State(app): State<AppState>,
    who: Principal,
    LibPath(rel): LibPath,
    req: Request,
) -> Result<Response, AppError> {
    // After the section check, so a hidden file is a 404 here too.
    if matches!(who.identity(), vaultauth::Identity::Guest { .. }) {
        // Guests browse and stream; downloading is for accounts.
        return Err(AppError::forbidden("downloads need an account"));
    }
    let lib = Arc::clone(&app.lib);
    let r = rel.clone();
    let Some((path, kind, _)) = blocking(move || lib.media_file(&r)).await? else {
        tracing::debug!(path = %rel, "requested media file unavailable");
        return Err(AppError::not_found());
    };
    let paced = limits::Paced::of(&req);
    let mut resp = serve_path(&path, req).await;
    resp.headers_mut().insert(header::CACHE_CONTROL, PRIVATE);
    let mut resp = pace(&app, paced, &rel, kind, resp);
    if let Some(name) = path.file_name().and_then(|n| n.to_str())
        && let Some(value) = attachment(name)
    {
        resp.headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(resp)
}

/// `attachment` header with an ASCII fallback plus the RFC 5987 UTF-8 name.
fn attachment(name: &str) -> Option<HeaderValue> {
    let ascii: String = name
        .chars()
        .map(|c| {
            if (c.is_ascii_graphic() || c == ' ') && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = utf8_percent_encode(name, views::SEGMENT);
    HeaderValue::from_str(&format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"
    ))
    .ok()
}

async fn thumbnail(
    State(app): State<AppState>,
    LibPath(rel): LibPath,
    req: Request,
    variant: Picture,
) -> Result<Response, AppError> {
    let app = &app;
    // Guests and signed-link holders make thumbnails in their own slots.
    let by = if limits::signed_in(&req) {
        thumbs::Requester::User
    } else {
        thumbs::Requester::Guest
    };
    let (lib, thumbs, meta) = (
        Arc::clone(&app.lib),
        Arc::clone(&app.thumbs),
        Arc::clone(&app.meta),
    );
    // One trip off the async workers: resolve the file (stat it for its
    // stamp), ask whether it has a stored cover, look in the cache.
    let r = rel.clone();
    let found = blocking(move || thumb_jobs::locate(&lib, &meta, &thumbs, &r, variant)).await?;
    let Some((source, cached)) = found else {
        tracing::debug!(path = %rel, "thumbnail source unavailable");
        return Err(AppError::not_found());
    };
    let has_cover = source.has_cover;
    let made = match cached {
        thumbs::Lookup::Hit(out) => Some(out),
        // Not made yet (the file was edited or replaced): show the last one
        // while the new one is made, rather than an empty card.
        thumbs::Lookup::Miss {
            latest: Some(stale),
        } => {
            if let Some(claim) = app.thumbs.refresh(&source.path, variant) {
                let app = app.clone();
                tokio::spawn(async move {
                    let _claim = claim;
                    make_thumbnail(&app, source, by).await;
                });
            }
            let mut resp = serve_path(&stale, req).await;
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return Ok(resp);
        }
        thumbs::Lookup::Miss { latest: None } => make_thumbnail(app, source, by).await,
        // A stored cover that can't be made into one shouldn't leave the
        // card empty: the cover-less thumbnail may still work.
        thumbs::Lookup::Failed if has_cover => {
            make_thumbnail(
                app,
                thumb_jobs::Source {
                    has_cover: false,
                    ..source
                },
                by,
            )
            .await
        }
        thumbs::Lookup::Failed => None,
    };
    let Some(cached) = made else {
        tracing::debug!(path = %rel, ?variant, "thumbnail unavailable");
        return Err(AppError::not_found());
    };
    // The URL stays the same when the file is edited or replaced, so the
    // browser must ask each time: `ServeFile` tags the cached thumbnail by its
    // size and mtime and answers 304 while it is the one the browser holds.
    // A new thumbnail is a new file (a carried-over one is the same file), so
    // its tag changes exactly when the picture may have. `private`: see
    // [`PRIVATE`].
    let mut resp = serve_path(&cached, req).await;
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=0, stale-while-revalidate=604800"),
    );
    Ok(resp)
}

#[cfg(test)]
mod local_address_tests {
    #[test]
    fn wildcards_become_localhost() {
        assert_eq!(super::local_address("0.0.0.0:3000"), "localhost:3000");
        assert_eq!(super::local_address("[::]:80"), "localhost:80");
        assert_eq!(super::local_address("127.0.0.1:3000"), "127.0.0.1:3000");
        assert_eq!(super::local_address("vault:3000"), "vault:3000");
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    #[tokio::test]
    async fn a_crash_s_temporary_files_are_removed_at_startup() {
        let tmp = crate::testutil::scratch();
        let mut settings = Settings::from_vars(&settings::Vars::from_pairs(&[])).unwrap();
        settings.media_root = tmp.path().join("media");
        settings.cache_dir = tmp.path().join("cache");
        settings.state_dir = tmp.path().join("state");
        let stale = [
            settings.cache_dir.join(".tmp-meta"),
            settings.cache_dir.join("thumbs/.tmp-1.jpg"),
            settings.cache_dir.join("tmp/.tmp-edit.mp4"),
            settings.state_dir.join(".tmp-sections"),
            settings.state_dir.join("users/a/.tmp-ratings"),
        ];
        for f in &stale {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, b"torn").unwrap();
        }
        std::fs::create_dir_all(&settings.media_root).unwrap();
        let kept = settings.cache_dir.join("thumbs/keep.jpg");
        std::fs::write(&kept, b"").unwrap();
        let _app = App::open(&settings).unwrap();
        for f in &stale {
            assert!(!f.exists(), "{}", f.display());
        }
        assert!(kept.exists());
    }
}

#[cfg(test)]
mod state_dir_tests {
    use super::open_state_dir;

    #[test]
    fn state_dir_must_not_overlap_the_cache_or_the_media() {
        let tmp = crate::testutil::scratch();
        let (cache, media) = (tmp.path().join("cache"), tmp.path().join("media"));
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&media).unwrap();
        let others = [cache.as_path(), media.as_path()];
        for bad in [
            cache.join("state"),
            cache.join("thumbs/state"),
            media.join("pro/state"),
            cache.clone(),
        ] {
            let err = open_state_dir(&bad, &others).unwrap_err();
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidInput,
                "{}",
                bad.display()
            );
        }
        // A STATE_DIR around the cache would put the cache inside it.
        let err = open_state_dir(tmp.path(), &others).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        let state = open_state_dir(&tmp.path().join("state"), &others).unwrap();
        state.write("ok", b"1").unwrap();
        // A second server on the same STATE_DIR is refused.
        assert!(open_state_dir(&tmp.path().join("state"), &others).is_err());
    }
}

#[cfg(test)]
mod panic_hook_tests {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_panic_hook_logs_then_runs_the_previous_hook() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let record = Arc::clone(&seen);
        let previous = std::panic::take_hook();
        // Stands in for the default hook, and still calls it, so panics in
        // other tests keep their usual output while this one is installed.
        std::panic::set_hook(super::logging_then(Box::new(move |info| {
            if let Some(message) = info.payload().downcast_ref::<&str>() {
                record.lock().unwrap().push((*message).to_owned());
            }
            previous(info);
        })));

        let log = Buffer::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let caught = tracing::subscriber::with_default(subscriber, || {
            std::panic::catch_unwind(|| panic!("hook chain probe"))
        });

        assert!(caught.is_err(), "the panic still unwinds as before");
        assert!(
            seen.lock().unwrap().iter().any(|m| m == "hook chain probe"),
            "the previous hook ran"
        );
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("ERROR"), "{log}");
        assert!(log.contains("panicked: hook chain probe"), "{log}");
        assert!(log.contains("main.rs"), "the location is logged: {log}");
    }
}
