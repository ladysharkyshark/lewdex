//! `/login`, `/logout`, `/setup/{token}`, `/account` and `/admin/users`.
//!
//! Cross-site posts never reach these forms: [`Auth::wrap`]'s CSRF layer
//! refuses them. Every page is `Cache-Control: no-store`: some show one-time links, and none should be
//! kept by anything.

use std::time::{Duration, Instant};

use axum::{
    Extension, Form, Router,
    extract::{FromRequestParts, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::Mac;
use maud::Html;
use serde::Deserialize;
use vaultclock::unix_secs;

use crate::{
    Account, Auth, COOKIE, Client, DEVICE_COOKIE, Role, UserId,
    pages::{self, MAX_PASSWORD, MIN_PASSWORD},
    secret,
    sessions::{self, Session, SessionUser, device_label},
    throttle::Key,
    users::{Refused, valid_username},
};

pub(crate) fn router(auth: Auth) -> Router {
    Router::new()
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/setup/{token}", get(setup_page).post(setup))
        .route("/account", get(account_page))
        .route("/account/sessions/end", post(end_session))
        .route("/account/sessions/end-all", post(end_all_sessions))
        .route("/account/links/revoke", post(revoke_links))
        .route("/account/tokens", post(create_token))
        .route("/account/tokens/revoke", post(revoke_token))
        .route("/account/password", post(change_password))
        .route("/admin/users", get(admin_page).post(admin_create))
        .route("/admin/users/{id}/reset", post(admin_reset))
        .route("/admin/users/{id}/role", post(admin_role))
        .route("/admin/users/{id}/remove", post(admin_remove))
        .with_state(auth.clone())
        .merge(crate::guest::router(auth))
}

/// A local path to go to after logging in; anything else is `/`.
pub fn safe_next(next: Option<&str>) -> String {
    match next {
        Some(n)
            if n.starts_with('/')
                && !n.starts_with("//")
                && !n.contains('\\')
                && !n.chars().any(char::is_control) =>
        {
            n.to_owned()
        }
        _ => "/".to_owned(),
    }
}

impl Auth {
    pub(crate) fn page(&self, status: StatusCode, title: &str, body: Html) -> Response {
        let mut resp = (status, (self.inner.page)(title, body)).into_response();
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp
    }

    pub(crate) fn not_found(&self) -> Response {
        self.page(
            StatusCode::NOT_FOUND,
            "Not found",
            pages::message("Not found", "That page doesn't exist."),
        )
    }

    /// Starts a new session for `account`, ending `current` (whatever
    /// session the browser had), and returns it with the `Set-Cookie`s that
    /// hand it over and mark the browser as a known device. The login token
    /// is always new, so no cookie from before the login, planted or not,
    /// is ever a session.
    fn log_in(
        &self,
        current: Option<SessionUser>,
        account: Account,
        headers: &HeaderMap,
    ) -> (SessionUser, [HeaderValue; 2]) {
        if let Some(old) = current {
            self.inner
                .logins
                .end(&sessions::key(&old.login), &old.account.id);
        }
        let device = device_label(
            headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok()),
        );
        let now = self.now();
        self.inner.logins.prune(now);
        let login = self.inner.logins.start(account.id.clone(), device, now);
        let cookies = [
            self.session_cookie(&login, self.inner.logins.first_max_age()),
            self.device_cookie(&account.id),
        ];
        (SessionUser { account, login }, cookies)
    }

    /// `Set-Cookie` for the known device cookie of `user`.
    fn device_cookie(&self, user: &UserId) -> HeaderValue {
        let expires = unix_secs(self.now()).saturating_add(DEVICE_TTL.as_secs());
        let tag = self.device_mac(user, expires).finalize().into_bytes();
        let value = format!("{user}.{expires}.{}", URL_SAFE_NO_PAD.encode(tag));
        let mut cookie = self.cookie(DEVICE_COOKIE, value);
        cookie
            .set_max_age(time::Duration::try_from(DEVICE_TTL).unwrap_or(time::Duration::days(365)));
        crate::header_value(&cookie)
    }

    fn device_mac(&self, user: &UserId, expires: u64) -> hmac::Hmac<sha2::Sha256> {
        let expires = expires.to_string();
        self.inner
            .links
            .mac(&[DEVICE_DOMAIN, user.as_str().as_bytes(), expires.as_bytes()])
    }

    /// Whether the request carries a genuine, unexpired known device cookie
    /// for `user`.
    fn known_device(&self, headers: &HeaderMap, user: &UserId) -> bool {
        let Some(value) = crate::read_cookie(headers, DEVICE_COOKIE) else {
            return false;
        };
        let mut parts = value.splitn(3, '.');
        let (Some(id), Some(expires), Some(tag)) = (parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        let (Ok(expires), Ok(tag)) = (expires.parse::<u64>(), URL_SAFE_NO_PAD.decode(tag)) else {
            return false;
        };
        id == user.as_str()
            && unix_secs(self.now()) < expires
            && self.device_mac(user, expires).verify_slice(&tag).is_ok()
    }

    /// How long until a password attempt on the account `name` (`id`, when
    /// it exists) may be made by `client`: the growing delay for that
    /// account from that address and for that address, and the account's
    /// hourly ceiling unless this browser is a known device for it.
    fn attempt_wait(
        &self,
        name: &str,
        id: Option<&UserId>,
        client: Client,
        headers: &HeaderMap,
    ) -> Duration {
        let now = Instant::now();
        let wait = self.inner.throttle.wait(&attempt_keys(name, client), now);
        if id.is_some_and(|id| self.known_device(headers, id)) {
            return wait;
        }
        wait.max(self.inner.throttle.ceiling_wait(name, now))
    }
}

/// Keeps the known device tag apart from media links under the same key.
const DEVICE_DOMAIN: &[u8] = b"lewdex known device v1";

/// How long a known device cookie lasts; every login renews it.
const DEVICE_TTL: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// What a password attempt on `name` by `client` counts against.
fn attempt_keys(name: &str, client: Client) -> Vec<Key> {
    let mut keys = vec![Key::AccountClient(name.to_owned(), client.key)];
    if client.ip.is_some() {
        keys.push(Key::Client(client.key));
    }
    keys
}

/// `resp` with `cookies` set.
fn with_cookies(mut resp: Response, cookies: impl IntoIterator<Item = HeaderValue>) -> Response {
    for cookie in cookies {
        resp.headers_mut().append(header::SET_COOKIE, cookie);
    }
    resp
}

/// Runs blocking work (Argon2, state file writes) off the async workers.
pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f)
        .await
        .expect("blocking auth task panicked")
}

fn hash(password: String) -> impl Future<Output = String> {
    blocking(move || password_auth::generate_hash(password))
}

async fn verify(password: String, hash: String) -> bool {
    blocking(move || password_auth::verify_password(password, &hash).is_ok()).await
}

/// Checks a new password and its confirmation.
pub(crate) fn new_password(password: &str, confirm: &str) -> Result<(), &'static str> {
    if password != confirm {
        return Err("The two passwords differ.");
    }
    let chars = password.chars().count();
    if chars < MIN_PASSWORD {
        return Err("Use at least 8 characters.");
    }
    if password.len() > MAX_PASSWORD {
        return Err("That password is too long (256 bytes at most).");
    }
    Ok(())
}

// ---------------------------------------------------------------- login

#[derive(Deserialize)]
struct NextQuery {
    next: Option<String>,
}

async fn login_page(
    State(auth): State<Auth>,
    session: Session,
    Query(q): Query<NextQuery>,
) -> Response {
    let next = safe_next(q.next.as_deref());
    if session.user().is_some() {
        return Redirect::to(&next).into_response();
    }
    auth.page(
        StatusCode::OK,
        "Log in",
        pages::login(&next, None, auth.users().is_empty()),
    )
}

#[derive(Deserialize)]
struct LoginForm {
    username: String,
    password: String,
    next: Option<String>,
}

/// The same answer for an unknown username and a wrong password.
const WRONG: &str = "Wrong username or password.";

async fn login(
    State(auth): State<Auth>,
    session: Session,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    let next = safe_next(form.next.as_deref());
    let name = valid_username(&form.username);
    let account = name.as_deref().and_then(|n| auth.users().by_name(n));
    // Unknown names are throttled too, so guessing names costs the same.
    let throttled = name.unwrap_or_else(|| {
        form.username
            .chars()
            .take(64)
            .collect::<String>()
            .to_lowercase()
    });
    let wait = auth.attempt_wait(
        &throttled,
        account.as_ref().map(|a| &a.id),
        client,
        &headers,
    );
    if !wait.is_zero() {
        let secs = wait.as_secs().max(1);
        let mut resp = auth.page(
            StatusCode::TOO_MANY_REQUESTS,
            "Log in",
            pages::login(
                &next,
                Some(&format!(
                    "Too many failed attempts. Try again in {secs} seconds."
                )),
                false,
            ),
        );
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(secs));
        return resp;
    }
    let stored = account.as_ref().and_then(|a| a.password_hash.clone());
    let (hash, real) = match stored {
        Some(h) => (h, true),
        None => (auth.inner.dummy_hash.clone(), false),
    };
    let right = verify(form.password, hash).await && real;
    let Some(account) = account.filter(|_| right) else {
        auth.inner.throttle.failed(
            &throttled,
            &attempt_keys(&throttled, client),
            Instant::now(),
        );
        tracing::debug!(client = ?client.ip, "failed login");
        return auth.page(
            StatusCode::UNAUTHORIZED,
            "Log in",
            pages::login(&next, Some(WRONG), false),
        );
    };
    auth.inner
        .throttle
        .succeeded(&Key::AccountClient(throttled, client.key));
    if !auth.inner.config.password_login.allows(account.is_admin()) {
        return auth.page(
            StatusCode::FORBIDDEN,
            "Log in",
            pages::login(
                &next,
                Some("Password login is turned off for this account. Use single sign-on."),
                false,
            ),
        );
    }
    let (_, cookies) = auth.log_in(session.user(), account, &headers);
    with_cookies(Redirect::to(&next).into_response(), cookies)
}

async fn logout(State(auth): State<Auth>, session: Session) -> Response {
    if let Some(user) = session.user() {
        auth.inner
            .logins
            .end(&sessions::key(&user.login), &user.account.id);
    }
    with_cookies(
        Redirect::to("/login").into_response(),
        [auth.cookie_removal(COOKIE)],
    )
}

// ---------------------------------------------------------------- setup

/// What a setup token is.
enum Setup {
    /// The first-admin link (only while there are no accounts).
    FirstAdmin,
    /// An account's setup link.
    Account(Account),
}

impl Auth {
    fn setup_kind(&self, token: &str, client: Client) -> Option<Setup> {
        let bootstrap = self.bootstrap_token();
        if let Some(b) = bootstrap
            && secret::digest(&b) == secret::digest(token)
        {
            // Anyone else gets the same answer as for a wrong token.
            return (client.local && self.users().is_empty()).then_some(Setup::FirstAdmin);
        }
        self.users().setup_link(token).map(Setup::Account)
    }

    fn dead_link(&self) -> Response {
        self.page(
            StatusCode::NOT_FOUND,
            "Link expired",
            pages::message(
                "This link doesn't work",
                "It has expired or was already used. Ask an admin for a new one.",
            ),
        )
    }
}

async fn setup_page(
    State(auth): State<Auth>,
    Extension(client): Extension<Client>,
    Path(token): Path<String>,
) -> Response {
    match auth.setup_kind(&token, client) {
        Some(Setup::FirstAdmin) => auth.page(
            StatusCode::OK,
            "Create the first admin",
            pages::first_admin(&token, None),
        ),
        Some(Setup::Account(a)) => auth.page(
            StatusCode::OK,
            "Choose a password",
            pages::setup(&token, &a.username, None),
        ),
        None => auth.dead_link(),
    }
}

#[derive(Deserialize)]
struct SetupForm {
    username: Option<String>,
    password: String,
    confirm: String,
}

async fn setup(
    State(auth): State<Auth>,
    session: Session,
    Extension(client): Extension<Client>,
    Path(token): Path<String>,
    headers: HeaderMap,
    Form(form): Form<SetupForm>,
) -> Response {
    let Some(kind) = auth.setup_kind(&token, client) else {
        return auth.dead_link();
    };
    let again = |message: &str| match &kind {
        Setup::FirstAdmin => auth.page(
            StatusCode::BAD_REQUEST,
            "Create the first admin",
            pages::first_admin(&token, Some(message)),
        ),
        Setup::Account(a) => auth.page(
            StatusCode::BAD_REQUEST,
            "Choose a password",
            pages::setup(&token, &a.username, Some(message)),
        ),
    };
    if let Err(message) = new_password(&form.password, &form.confirm) {
        return again(message);
    }
    let hashed = hash(form.password).await;
    let users = auth.users().clone();
    let result = match &kind {
        Setup::FirstAdmin => {
            let username = form.username.unwrap_or_default();
            if valid_username(&username).is_none() {
                return again(&Refused::BadName.to_string());
            }
            blocking(move || {
                let id = users.create_first_admin(&username, hashed)?;
                users.get(&id).ok_or(Refused::NoSuchUser)
            })
            .await
        }
        Setup::Account(a) => {
            let (token, tokens, id) = (token.clone(), auth.inner.tokens.clone(), a.id.clone());
            blocking(move || {
                tokens.revoke_all(&id)?;
                users.redeem(&token, hashed)
            })
            .await
        }
    };
    let account = match result {
        Ok(a) => a,
        Err(e) => return again(&e.to_string()),
    };
    if matches!(kind, Setup::FirstAdmin) {
        *auth.inner.bootstrap.lock() = None;
        tracing::info!(user = %account.id, "first admin created");
    }
    auth.inner.logins.end_all(&account.id);
    let (_, cookies) = auth.log_in(session.user(), account, &headers);
    with_cookies(Redirect::to("/").into_response(), cookies)
}

// ---------------------------------------------------------------- account

impl Auth {
    fn account_view(
        &self,
        user: &SessionUser,
        error: Option<&str>,
        notice: Option<&str>,
        status: StatusCode,
    ) -> Response {
        let logins = self.inner.logins.of(&user.account.id);
        let current = sessions::key(&user.login);
        let handles: Vec<String> = logins.iter().map(|(key, _)| handle(key)).collect();
        let rows: Vec<_> = logins
            .iter()
            .zip(&handles)
            .map(|((key, login), h)| pages::SessionRow {
                handle: h,
                login,
                current: *key == current,
            })
            .collect();
        self.page(
            status,
            "Account",
            pages::account(
                &user.account,
                &self.account_sections(&user.account.id),
                &rows,
                &self.inner.tokens.of(&user.account.id),
                error,
                notice,
            ),
        )
    }
}

/// What the account page calls a session: the start of its key, not its
/// login token, which is as good as the session itself.
fn handle(key: &sessions::Key) -> String {
    secret::hex(&key[..8])
}

fn to_login(path: &str) -> Response {
    let next: String = form_urlencoded::byte_serialize(path.as_bytes()).collect();
    Redirect::to(&format!("/login?next={next}")).into_response()
}

async fn account_page(State(auth): State<Auth>, session: Session) -> Response {
    match session.user() {
        Some(user) => auth.account_view(&user, None, None, StatusCode::OK),
        None => to_login("/account"),
    }
}

#[derive(Deserialize)]
struct EndForm {
    session: String,
}

async fn end_session(
    State(auth): State<Auth>,
    session: Session,
    Form(form): Form<EndForm>,
) -> Response {
    let Some(user) = session.user() else {
        return to_login("/account");
    };
    let target = auth
        .inner
        .logins
        .of(&user.account.id)
        .into_iter()
        .find(|(key, _)| handle(key) == form.session);
    if let Some((key, _)) = target {
        auth.inner.logins.end(&key, &user.account.id);
        if key == sessions::key(&user.login) {
            return with_cookies(
                Redirect::to("/login").into_response(),
                [auth.cookie_removal(COOKIE)],
            );
        }
    }
    Redirect::to("/account").into_response()
}

/// Logs out everywhere, which ends the account's signed links and app
/// tokens too.
async fn end_all_sessions(State(auth): State<Auth>, session: Session) -> Response {
    let Some(user) = session.user() else {
        return to_login("/account");
    };
    let (users, tokens, id) = (
        auth.users().clone(),
        auth.inner.tokens.clone(),
        user.account.id.clone(),
    );
    let ended = blocking(move || {
        tokens.revoke_all(&id)?;
        users.revoke_links(&id)
    });
    if let Err(e) = ended.await {
        return auth.account_view(
            &user,
            Some(&e.to_string()),
            None,
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    }
    auth.inner.logins.end_all(&user.account.id);
    with_cookies(
        Redirect::to("/login").into_response(),
        [auth.cookie_removal(COOKIE)],
    )
}

async fn revoke_links(State(auth): State<Auth>, session: Session) -> Response {
    let Some(user) = session.user() else {
        return to_login("/account");
    };
    let (users, id) = (auth.users().clone(), user.account.id.clone());
    match blocking(move || users.revoke_links(&id)).await {
        Ok(()) => auth.account_view(
            &user,
            None,
            Some("Every link you shared has stopped working."),
            StatusCode::OK,
        ),
        Err(e) => auth.account_view(
            &user,
            Some(&e.to_string()),
            None,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

#[derive(Deserialize)]
struct TokenForm {
    label: String,
    /// How long it works; 0 for no end.
    days: u32,
}

/// Makes an app token and shows it, once.
async fn create_token(
    State(auth): State<Auth>,
    session: Session,
    Form(form): Form<TokenForm>,
) -> Response {
    let Some(user) = session.user() else {
        return to_login("/account");
    };
    let (tokens, id) = (auth.inner.tokens.clone(), user.account.id.clone());
    let lifetime =
        (form.days > 0).then(|| Duration::from_secs(u64::from(form.days) * 24 * 60 * 60));
    match blocking(move || tokens.issue(id, &form.label, lifetime)).await {
        Ok(token) => {
            tracing::info!(user = %user.account.id, "app token created");
            auth.page(StatusCode::OK, "New app token", pages::new_token(&token))
        }
        Err(e) => auth.account_view(
            &user,
            Some(&Refused::from(e).to_string()),
            None,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

#[derive(Deserialize)]
struct RevokeForm {
    token: String,
}

async fn revoke_token(
    State(auth): State<Auth>,
    session: Session,
    Form(form): Form<RevokeForm>,
) -> Response {
    let Some(user) = session.user() else {
        return to_login("/account");
    };
    let (tokens, id) = (auth.inner.tokens.clone(), user.account.id.clone());
    match blocking(move || tokens.revoke(&id, &form.token)).await {
        Ok(()) => Redirect::to("/account").into_response(),
        Err(e) => auth.account_view(
            &user,
            Some(&Refused::from(e).to_string()),
            None,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

#[derive(Deserialize)]
struct PasswordForm {
    current: String,
    password: String,
    confirm: String,
}

async fn change_password(
    State(auth): State<Auth>,
    session: Session,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Form(form): Form<PasswordForm>,
) -> Response {
    let Some(user) = session.user() else {
        return to_login("/account");
    };
    let name = &user.account.username;
    let wait = auth.attempt_wait(name, Some(&user.account.id), client, &headers);
    if !wait.is_zero() {
        let message = format!(
            "Too many wrong passwords. Try again in {} seconds.",
            wait.as_secs().max(1)
        );
        return auth.account_view(&user, Some(&message), None, StatusCode::TOO_MANY_REQUESTS);
    }
    let right = match user.account.password_hash.clone() {
        Some(h) => verify(form.current, h).await,
        None => false,
    };
    if !right {
        auth.inner
            .throttle
            .failed(name, &attempt_keys(name, client), Instant::now());
        return auth.account_view(
            &user,
            Some("The current password is wrong."),
            None,
            StatusCode::BAD_REQUEST,
        );
    }
    if let Err(message) = new_password(&form.password, &form.confirm) {
        return auth.account_view(&user, Some(message), None, StatusCode::BAD_REQUEST);
    }
    let hashed = hash(form.password).await;
    let (users, tokens, id) = (
        auth.users().clone(),
        auth.inner.tokens.clone(),
        user.account.id.clone(),
    );
    let changed = blocking(move || {
        tokens.revoke_all(&id)?;
        users.set_password(&id, hashed)
    });
    let account = match changed.await {
        Ok(a) => a,
        Err(e) => {
            return auth.account_view(
                &user,
                Some(&e.to_string()),
                None,
                StatusCode::INTERNAL_SERVER_ERROR,
            );
        }
    };
    // Every session ends; this browser gets a new one.
    auth.inner.logins.end_all(&account.id);
    let (user, cookies) = auth.log_in(None, account, &headers);
    let page = auth.account_view(
        &user,
        None,
        Some("Password changed. Your other sessions were logged out, and your app tokens and shared links stopped working."),
        StatusCode::OK,
    );
    with_cookies(page, cookies)
}

// ---------------------------------------------------------------- admin

/// The logged-in admin, as an extractor. Anyone else gets the 404 page:
/// admin pages don't exist for them.
pub(crate) struct Admin(pub SessionUser);

impl FromRequestParts<Auth> for Admin {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, auth: &Auth) -> Result<Admin, Response> {
        let Ok(Session(user)) = Session::from_request_parts(parts, auth).await;
        match user {
            Some(u) if u.account.is_admin() => Ok(Admin(u)),
            _ => Err(auth.not_found()),
        }
    }
}

impl Auth {
    fn admin_view(
        &self,
        me: &Account,
        error: Option<&str>,
        link: Option<(&str, &str)>,
        status: StatusCode,
    ) -> Response {
        let accounts = self.users().list();
        let pending = self.users().pending_setup();
        self.page(
            status,
            "Accounts",
            pages::admin_users(me, &accounts, &pending, error, link),
        )
    }
}

async fn admin_page(State(auth): State<Auth>, Admin(me): Admin) -> Response {
    auth.admin_view(&me.account, None, None, StatusCode::OK)
}

#[derive(Deserialize)]
struct CreateForm {
    username: String,
    role: Role,
}

async fn admin_create(
    State(auth): State<Auth>,
    Admin(me): Admin,
    Form(form): Form<CreateForm>,
) -> Response {
    let role = form.role;
    let (users, ttl, name) = (
        auth.users().clone(),
        auth.inner.config.setup_link_ttl,
        form.username,
    );
    match blocking(move || users.create(&name, role, ttl)).await {
        Ok((id, token)) => {
            let username = auth
                .users()
                .get(&id)
                .map(|a| a.username)
                .unwrap_or_default();
            tracing::info!(user = %id, ?role, "account created");
            auth.admin_view(
                &me.account,
                None,
                Some((&username, &format!("/setup/{token}"))),
                StatusCode::OK,
            )
        }
        Err(e) => auth.admin_view(
            &me.account,
            Some(&e.to_string()),
            None,
            StatusCode::BAD_REQUEST,
        ),
    }
}

fn parse_id(id: &str) -> Option<UserId> {
    id.parse().ok()
}

async fn admin_reset(
    State(auth): State<Auth>,
    Admin(me): Admin,
    Path(id): Path<String>,
) -> Response {
    let Some(id) = parse_id(&id) else {
        return auth.not_found();
    };
    let (users, ttl, target) = (
        auth.users().clone(),
        auth.inner.config.setup_link_ttl,
        id.clone(),
    );
    match blocking(move || users.reset(&target, ttl)).await {
        Ok(token) => {
            let username = auth
                .users()
                .get(&id)
                .map(|a| a.username)
                .unwrap_or_default();
            auth.admin_view(
                &me.account,
                None,
                Some((&username, &format!("/setup/{token}"))),
                StatusCode::OK,
            )
        }
        Err(e) => auth.admin_view(
            &me.account,
            Some(&e.to_string()),
            None,
            StatusCode::BAD_REQUEST,
        ),
    }
}

#[derive(Deserialize)]
struct RoleForm {
    role: Role,
}

async fn admin_role(
    State(auth): State<Auth>,
    Admin(me): Admin,
    Path(id): Path<String>,
    Form(form): Form<RoleForm>,
) -> Response {
    let role = form.role;
    let Some(id) = parse_id(&id) else {
        return auth.admin_view(
            &me.account,
            Some("Unknown account."),
            None,
            StatusCode::BAD_REQUEST,
        );
    };
    let users = auth.users().clone();
    let target = id.clone();
    match blocking(move || users.set_role(&target, role)).await {
        Ok(()) => {
            tracing::info!(user = %id, ?role, "role changed");
            Redirect::to("/admin/users").into_response()
        }
        Err(e) => auth.admin_view(
            &me.account,
            Some(&e.to_string()),
            None,
            StatusCode::BAD_REQUEST,
        ),
    }
}

async fn admin_remove(
    State(auth): State<Auth>,
    Admin(me): Admin,
    Path(id): Path<String>,
) -> Response {
    let Some(id) = parse_id(&id) else {
        return auth.not_found();
    };
    let (users, hooks, target) = (auth.users().clone(), auth.clone(), id.clone());
    let removed = blocking(move || {
        users.remove(&target)?;
        hooks.removed(&target);
        Ok::<_, Refused>(())
    });
    match removed.await {
        Ok(()) => {
            auth.inner.logins.end_all(&id);
            tracing::info!(user = %id, "account removed");
            Redirect::to("/admin/users").into_response()
        }
        Err(e) => auth.admin_view(
            &me.account,
            Some(&e.to_string()),
            None,
            StatusCode::BAD_REQUEST,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_stays_on_this_site() {
        assert_eq!(safe_next(Some("/pro/x?y=1")), "/pro/x?y=1");
        for bad in [
            None,
            Some(""),
            Some("https://evil"),
            Some("//evil"),
            Some("/\\evil"),
            Some("/a\nb"),
            Some("x"),
        ] {
            assert_eq!(safe_next(bad), "/", "{bad:?}");
        }
    }

    #[test]
    fn new_passwords() {
        assert!(new_password("longenough", "longenough").is_ok());
        assert!(new_password("longenough", "longenougH").is_err());
        assert!(new_password("short", "short").is_err());
        let long = "x".repeat(MAX_PASSWORD + 1);
        assert!(new_password(&long, &long).is_err());
        // Length counts characters, not bytes.
        assert!(new_password("ääääääää", "ääääääää").is_ok());
    }
}
