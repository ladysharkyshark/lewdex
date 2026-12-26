//! Accounts, password login and sessions, kept apart from the rest of
//! Lewdex so the whole thing can be swapped for single sign-on later.
//!
//! The app sees three things:
//!
//! * [`Auth::routes`] (`/login`, `/logout`, `/setup/{token}`, `/account`,
//!   `/admin/users`) and [`Auth::wrap`], the layers that put an
//!   [`Identity`] (and a [`Client`]) into every request's extensions;
//!   [`Auth::apply`] does both;
//! * [`Identity`], also an extractor: `Stranger`, `Guest { pass }` or
//!   `User { id, admin }`;
//! * [`Auth::users`], for asking whether an account still exists and what
//!   it is called.
//!
//! Sessions work like guest passes: the session cookie holds a login token
//! minted at login and checked against an in-memory table on every request
//! (see `sessions`). Passwords are hashed with `password-auth` (Argon2id).
//! Accounts live in `STATE_DIR/auth/users.json` (see [`users`]); sessions
//! in `STATE_DIR/auth/sessions.bin` and `sessions.log`, by the hash of their
//! token, so they survive a restart.
//!
//! The crate does not decide what anybody may see: that is the app's job,
//! from the [`Identity`]. It only refuses its own admin pages to non-admins.

#![forbid(unsafe_code)]

mod client;
mod config;
mod guest;
mod identity;
pub mod links;
mod pages;
pub mod passes;
mod routes;
mod secret;
mod sessions;
mod throttle;
mod tokens;
pub mod users;

use parking_lot::Mutex;
use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Router,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use cookie::{Cookie, SameSite};
use maud::Html;
use statedir::StateDir;
use tower_http::csrf::{CsrfLayer, ProtectionError};

pub use client::{Client, ClientKey};
pub use config::{Config, PassLifetimes, PasswordLogin};
pub use identity::{Identity, PassId, UserId};
pub use links::{MediaLinks, Minted};
pub use passes::{Pass, Passes};
pub use routes::safe_next;
pub use users::{Account, Role, Users};
pub use vaultclock::{Clock, ManualClock, SystemClock};

/// Makes the first admin with a password, for the app's `create-admin`
/// command: the way in when the loopback-only first-admin link can't be
/// opened, as in a container. `state` is locked, so no server is running.
/// Same rules as the setup page; refused once any account exists.
pub fn create_first_admin(
    state: &StateDir,
    username: &str,
    password: &str,
    confirm: &str,
) -> Result<Account, String> {
    let users = Users::open(
        state.subdir("auth").map_err(|e| e.to_string())?,
        Arc::new(SystemClock),
    )
    .map_err(|e| e.to_string())?;
    if !users.is_empty() {
        return Err("accounts already exist; an admin makes more at /admin/users".to_owned());
    }
    if users::valid_username(username).is_none() {
        return Err(users::Refused::BadName.to_string());
    }
    routes::new_password(password, confirm)?;
    let id = users
        .create_first_admin(username, password_auth::generate_hash(password))
        .map_err(|e| e.to_string())?;
    users
        .get(&id)
        .ok_or_else(|| users::Refused::NoSuchUser.to_string())
}

/// Name of the session cookie. Like every cookie of this crate it carries
/// the `__Host-` prefix, so browsers only take it from this exact host,
/// over HTTPS, with `Path=/` and no `Domain`: a sibling subdomain can't
/// plant or overwrite it.
pub const COOKIE: &str = "__Host-lewdex_session";

/// Name of the guest pass cookie: `<pass id>.<secret>`, set by the pass
/// link and lasting until the pass expires.
pub const GUEST_COOKIE: &str = "__Host-lewdex_guest";

/// Name of the known device cookie: `<user id>.<expiry>.<tag>`, signed
/// like a media link and set at every login. It lets that browser past the
/// per-account ceiling on failed logins (see `throttle`), and does nothing
/// else.
pub const DEVICE_COOKIE: &str = "__Host-lewdex_device";

/// Renders a page: a title and the body. The app passes its own, so these
/// pages share its header and stylesheet.
pub type PageFn = Arc<dyn Fn(&str, Html) -> Html + Send + Sync>;

/// The auth service. Cheap to clone.
#[derive(Clone)]
pub struct Auth {
    inner: Arc<Inner>,
}

struct Inner {
    config: Config,
    users: Users,
    passes: Passes,
    links: MediaLinks,
    tokens: tokens::Tokens,
    logins: sessions::Logins,
    throttle: throttle::Throttle,
    /// The first-admin link's secret, while there are no accounts.
    bootstrap: Mutex<Option<String>>,
    page: PageFn,
    /// A hash to verify against when the username is unknown, so a wrong
    /// name takes as long as a wrong password.
    dummy_hash: String,
    /// Called with each removed account, after the removal is saved.
    on_removed: Mutex<Vec<RemovedHook>>,
    /// Sections the app adds to the account page.
    account_sections: Mutex<Vec<AccountSection>>,
}

/// See [`Auth::on_account_removed`].
pub type RemovedHook = Arc<dyn Fn(&UserId) + Send + Sync>;

/// See [`Auth::account_section`].
pub type AccountSection = Arc<dyn Fn(&UserId) -> Html + Send + Sync>;

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Auth")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

impl Auth {
    /// Opens the account store in `state/auth`. With no accounts yet, a
    /// one-time first-admin link is logged; it only works from this machine
    /// (see [`Client::local`]).
    pub fn open(state: &StateDir, config: Config, page: PageFn) -> std::io::Result<Auth> {
        let dir = state.subdir("auth")?;
        let users = Users::open(dir.clone(), Arc::clone(&config.clock))?;
        let passes = Passes::open(dir.clone(), Arc::clone(&config.clock))?;
        let tokens = tokens::Tokens::open(dir.clone(), Arc::clone(&config.clock))?;
        let links = MediaLinks::open(
            &dir,
            users.clone(),
            config.media_link_ttl,
            Arc::clone(&config.clock),
        )?;
        let logins = sessions::Logins::open(
            &dir,
            config.session_ttl,
            config.absolute_session_ttl,
            config.clock.now(),
        )?;
        // The caller shows the link ([`Auth::bootstrap_token`]): it knows
        // the address and where its logs go.
        let bootstrap = users.is_empty().then(secret::token);
        tracing::info!(
            password_login = ?config.password_login,
            session_ttl_s = config.session_ttl.as_secs(),
            absolute_session_ttl_s = config.absolute_session_ttl.as_secs(),
            setup_link_ttl_s = config.setup_link_ttl.as_secs(),
            accounts = users.list().len(),
            "authentication ready"
        );
        Ok(Auth {
            inner: Arc::new(Inner {
                users,
                passes,
                links,
                tokens,
                logins,
                throttle: throttle::Throttle::new(config.login_failures_per_hour),
                bootstrap: Mutex::new(bootstrap),
                page,
                dummy_hash: password_auth::generate_hash(secret::token()),
                on_removed: Mutex::default(),
                account_sections: Mutex::default(),
                config,
            }),
        })
    }

    /// The account store.
    pub fn users(&self) -> &Users {
        &self.inner.users
    }

    /// The guest pass store.
    pub fn passes(&self) -> &Passes {
        &self.inner.passes
    }

    /// Signed media links.
    pub fn media_links(&self) -> &MediaLinks {
        &self.inner.links
    }

    /// Runs `hook` whenever an account is removed, after the removal is
    /// saved, so whatever is stored for that user can go with it. It runs on
    /// a blocking thread: it may touch the disk.
    pub fn on_account_removed(&self, hook: impl Fn(&UserId) + Send + Sync + 'static) {
        self.inner.on_removed.lock().push(Arc::new(hook));
    }

    /// Adds a section to the account page, rendered by `section` for the
    /// signed-in user, after the account details and before the sessions,
    /// in the order added. It runs on the request's task, so it must not
    /// block. Its forms post to the app's own routes.
    pub fn account_section(&self, section: impl Fn(&UserId) -> Html + Send + Sync + 'static) {
        self.inner.account_sections.lock().push(Arc::new(section));
    }

    /// The app's account-page sections for `id`.
    fn account_sections(&self, id: &UserId) -> Html {
        let sections = self.inner.account_sections.lock().clone();
        maud::html! {
            @for section in &sections { (section(id)) }
        }
    }

    /// Drops the tokens of the removed account `id` and runs the removal
    /// hooks. Blocking.
    fn removed(&self, id: &UserId) {
        // They stopped working with the account; this only tidies the file.
        if let Err(error) = self.inner.tokens.revoke_all(id) {
            tracing::error!(%error, "cannot delete a removed account's app tokens");
        }
        let hooks = self.inner.on_removed.lock().clone();
        for hook in hooks {
            hook(id);
        }
    }

    /// The first-admin link's token, while there are no accounts. For
    /// tests and for printing it somewhere other than the log.
    pub fn bootstrap_token(&self) -> Option<String> {
        self.inner.bootstrap.lock().clone()
    }

    /// `app` plus [`Auth::routes`], wrapped by [`Auth::wrap`].
    pub fn apply(&self, app: Router) -> Router {
        self.wrap(app.merge(self.routes()))
    }

    /// This crate's routes: `/login`, `/logout`, `/setup/{token}`,
    /// `/account` and `/admin/users`. Their forms check `Origin`
    /// themselves; strangers must be able to reach `/login` and `/setup`.
    pub fn routes(&self) -> Router {
        routes::router(self.clone())
    }

    /// Wraps `app` in the layers that give every request a [`Client`] and
    /// an [`Identity`] (as request extensions), outside of which
    /// [`CsrfLayer`] refuses every cross-site write (any method but `GET`,
    /// `HEAD` and `OPTIONS`) to every route: from `Sec-Fetch-Site`, or else
    /// from `Origin` against `Host`; a request with neither is not from a
    /// browser. A request with an app token skips that check, since no
    /// other site can know the token, and is only ever the token's (see
    /// `token_only`). The app's own access guard goes inside (it reads the
    /// identity); anything that sets [`Client`] from trusted proxies goes
    /// outside.
    pub fn wrap(&self, app: Router) -> Router {
        app.layer(middleware::from_fn_with_state(self.clone(), identify))
            .layer(CsrfLayer::new().with_rejection_response(cross_site))
            .layer(middleware::from_fn(token_only))
    }

    fn now(&self) -> std::time::SystemTime {
        self.inner.config.clock.now()
    }

    /// A cookie of this crate: `HttpOnly`, `SameSite=Lax`, the whole site
    /// with no `Domain` (as `__Host-` needs), and `Secure` unless the config
    /// says otherwise.
    fn cookie(&self, name: &'static str, value: String) -> Cookie<'static> {
        Cookie::build((name, value))
            .http_only(true)
            .same_site(SameSite::Lax)
            .secure(self.inner.config.secure_cookie)
            .path("/")
            .build()
    }

    /// `Set-Cookie` for the session cookie holding `login`, lasting
    /// `max_age`.
    pub(crate) fn session_cookie(&self, login: &str, max_age: Duration) -> HeaderValue {
        let mut cookie = self.cookie(COOKIE, login.to_owned());
        cookie.set_max_age(time::Duration::try_from(max_age).unwrap_or(time::Duration::days(30)));
        header_value(&cookie)
    }

    /// `Set-Cookie` that deletes the cookie `name`.
    pub(crate) fn cookie_removal(&self, name: &'static str) -> HeaderValue {
        let mut cookie = self.cookie(name, String::new());
        cookie.make_removal();
        header_value(&cookie)
    }
}

/// Test support (feature `test-support`, for the app's dev-dependency
/// only): a request carrying this extension gets this identity instead of
/// the one its session would give. Nothing outside the process can add an
/// extension, and release builds don't have the type.
#[cfg(feature = "test-support")]
#[derive(Clone, Debug)]
pub struct AssumeIdentity(pub Identity);

/// Identities for tests (feature `test-support`, and this crate's own
/// tests): the one set every test uses.
#[cfg(any(test, feature = "test-support"))]
pub mod fixtures {
    use crate::{Identity, PassId};

    /// The admin.
    pub fn admin() -> Identity {
        Identity::User {
            id: format!("{:032x}", 0xad).parse().expect("a valid user ID"),
            admin: true,
        }
    }

    /// User number `n`, not an admin.
    pub fn user(n: u8) -> Identity {
        Identity::User {
            id: format!("{n:032x}").parse().expect("a valid user ID"),
            admin: false,
        }
    }

    /// A guest, on pass `p`.
    pub fn guest() -> Identity {
        Identity::Guest {
            pass: PassId::new("p".to_owned()),
        }
    }
}

/// What [`CsrfLayer`] answers a cross-site write with.
fn cross_site(error: ProtectionError) -> Response {
    tracing::warn!(%error, "refused a cross-site request");
    (StatusCode::FORBIDDEN, "cross-site request refused").into_response()
}

fn header_value(cookie: &Cookie<'_>) -> HeaderValue {
    HeaderValue::from_str(&cookie.to_string()).expect("a cookie is a valid header value")
}

/// The value of the request's cookie `name`, if it has one.
pub(crate) fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(Cookie::split_parse)
        .filter_map(Result::ok)
        .find(|c| c.name() == name)
        .map(|c| c.value().to_owned())
}

/// The app token in `Authorization: Bearer <token>`, if there is one.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let (scheme, token) = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// Makes a request with an app token stand on the token alone: without its
/// cookies it can't be anyone else's, so the headers that would have
/// [`CsrfLayer`] refuse a web app on another origin can go too.
async fn token_only(mut req: Request, next: Next) -> Response {
    if bearer(req.headers()).is_some() {
        for name in ["cookie", "origin", "sec-fetch-site"] {
            req.headers_mut().remove(name);
        }
    }
    next.run(req).await
}

/// What a request with an unknown, expired or revoked app token gets, on
/// every route: the shape of the app's own JSON errors.
fn bad_token() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        axum::Json(serde_json::json!({
            "error": "this token is wrong, expired or revoked",
            "field": null,
        })),
    )
        .into_response()
}

/// Fills in [`Client`] (unless an outer layer did) and [`Identity`]: the
/// account of an app token (a bad one is refused, see [`bad_token`]), else
/// a logged-in session, else a valid guest pass cookie. A session cookie
/// that is in use has its lifetime renewed now and then; a guest cookie
/// whose pass was revoked or has expired is cleared on the way out.
async fn identify(State(auth): State<Auth>, mut req: Request, next: Next) -> Response {
    if req.extensions().get::<Client>().is_none() {
        let peer = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0);
        let client = Client::resolve(peer, req.headers(), &[]);
        req.extensions_mut().insert(client);
    }
    #[cfg(feature = "test-support")]
    if let Some(AssumeIdentity(identity)) = req.extensions().get::<AssumeIdentity>().cloned() {
        req.extensions_mut().insert(identity);
        return next.run(req).await;
    }
    if let Some(token) = bearer(req.headers()) {
        let account = auth
            .inner
            .tokens
            .check(token)
            .and_then(|id| auth.users().get(&id));
        let Some(account) = account else {
            return bad_token();
        };
        req.extensions_mut().insert(Identity::User {
            admin: account.is_admin(),
            id: account.id,
        });
        return next.run(req).await;
    }
    let mut renew = None;
    let user = read_cookie(req.headers(), COOKIE).and_then(|login| {
        let (id, max_age) = auth.inner.logins.touch(&login, auth.now())?;
        let account = auth.users().get(&id)?;
        renew = max_age.map(|m| (login.clone(), m));
        Some(sessions::SessionUser { account, login })
    });
    req.extensions_mut().insert(sessions::Session(user.clone()));
    let mut stale_guest = false;
    let identity = match user {
        Some(user) => Identity::User {
            id: user.account.id.clone(),
            admin: user.account.is_admin(),
        },
        None => match guest::presented(req.headers()) {
            Some((id, secret)) => match auth.passes().check(&id, &secret) {
                Some(pass) => Identity::Guest { pass: pass.id },
                None => {
                    stale_guest = true;
                    Identity::Stranger
                }
            },
            None => Identity::Stranger,
        },
    };
    req.extensions_mut().insert(identity);
    let mut resp = next.run(req).await;
    // Not if the request itself ended the session (a logout).
    if let Some((login, max_age)) = renew.filter(|(l, _)| auth.inner.logins.contains(l)) {
        resp.headers_mut()
            .append(header::SET_COOKIE, auth.session_cookie(&login, max_age));
    }
    if stale_guest {
        resp.headers_mut()
            .append(header::SET_COOKIE, auth.cookie_removal(GUEST_COOKIE));
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_first_admin_makes_one_admin_then_refuses() {
        let tmp = tempfile::tempdir().unwrap();
        let state = StateDir::open(tmp.path().join("state")).unwrap();
        let admin = create_first_admin(&state, "Aya", "long enough", "long enough").unwrap();
        assert_eq!(admin.username, "aya");
        assert!(admin.is_admin());
        let hash = admin.password_hash.unwrap();
        assert!(password_auth::verify_password("long enough", &hash).is_ok());

        let again = create_first_admin(&state, "other", "long enough", "long enough");
        assert!(again.unwrap_err().contains("already exist"));
        // And it was written: a fresh store sees it.
        let users = Users::open(state.subdir("auth").unwrap(), Arc::new(SystemClock)).unwrap();
        assert!(users.by_name("aya").is_some_and(|a| a.is_admin()));
    }

    #[test]
    fn create_first_admin_checks_like_the_setup_page() {
        let tmp = tempfile::tempdir().unwrap();
        let state = StateDir::open(tmp.path()).unwrap();
        for (name, password, confirm) in [
            ("no spaces", "long enough", "long enough"),
            ("aya", "short", "short"),
            ("aya", "long enough", "long enougH"),
        ] {
            assert!(create_first_admin(&state, name, password, confirm).is_err());
        }
        let users = Users::open(state.subdir("auth").unwrap(), Arc::new(SystemClock)).unwrap();
        assert!(users.is_empty());
    }
}
