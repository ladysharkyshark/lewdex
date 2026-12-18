//! `/login`, `/logout`, `/setup/{token}`, `/account` and `/admin/users`.
//!
//! Every form here posts without the app's `X-PornVault-Request` header (a
//! plain HTML form can't send one), so every POST is checked for a
//! same-origin `Origin` instead ([`same_origin`]). Every page is
//! `Cache-Control: no-store`: some show one-time links, and none should be
//! kept by anything.

use std::time::Instant;

use axum::{
    Extension, Form, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use axum_login::AuthSession;
use maud::Html;
use serde::Deserialize;

use crate::{
    Account, Auth, Client, Role, UserId,
    pages::{self, MAX_PASSWORD, MIN_PASSWORD},
    secret,
    sessions::{Backend, SessionUser, device_label},
    throttle::Key,
    users::{Refused, valid_username},
};

pub(crate) type Session = AuthSession<Backend>;

pub(crate) fn router(auth: Auth) -> Router {
    Router::new()
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/setup/{token}", get(setup_page).post(setup))
        .route("/account", get(account_page))
        .route("/account/sessions/end", post(end_session))
        .route("/account/sessions/end-all", post(end_all_sessions))
        .route("/account/password", post(change_password))
        .route("/admin/users", get(admin_page).post(admin_create))
        .route("/admin/users/{id}/reset", post(admin_reset))
        .route("/admin/users/{id}/role", post(admin_role))
        .route("/admin/users/{id}/remove", post(admin_remove))
        .with_state(auth.clone())
        .merge(crate::guest::router(auth))
}

/// May this form post be acted on? Browsers send `Origin` with every POST
/// (and `Sec-Fetch-Site`); a cross-site one is refused. A request with
/// neither comes from a script, not from a page another site controls.
pub fn same_origin(h: &HeaderMap) -> bool {
    if let Some(site) = h.get("sec-fetch-site")
        && !matches!(site.as_bytes(), b"same-origin" | b"none")
    {
        return false;
    }
    let Some(origin) = h.get(header::ORIGIN) else {
        return true;
    };
    let (Ok(origin), Some(Ok(host))) = (
        origin.to_str(),
        h.get(header::HOST).map(HeaderValue::to_str),
    ) else {
        return false;
    };
    origin.split_once("://").is_some_and(|(scheme, authority)| {
        matches!(scheme, "http" | "https") && authority.eq_ignore_ascii_case(host)
    })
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

    pub(crate) fn cross_site(&self) -> Response {
        self.page(
            StatusCode::FORBIDDEN,
            "Refused",
            pages::message("Refused", "That form was sent from another site."),
        )
    }

    /// Starts a session for `account` in `session` and records it.
    async fn log_in(
        &self,
        session: &Session,
        raw: &tower_sessions::Session,
        account: Account,
        headers: &HeaderMap,
    ) -> Result<(), Response> {
        let device = device_label(
            headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok()),
        );
        // Always a fresh session ID: `axum-login` only rotates it for a
        // session that never had a user, so a session planted by someone
        // else (their own, or a revoked one) would otherwise carry over.
        if let Some(old) = Auth::current(session).await {
            self.inner.logins.end(&old.login, &old.account.id);
        }
        let reset = match session.logout().await {
            // `flush` keeps the record's old ID for the next save; a new
            // one has to be asked for.
            Ok(_) => raw.cycle_id().await.map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(error) = reset {
            tracing::error!(%error, "cannot reset the session before logging in");
            return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        let login = self
            .inner
            .logins
            .start(account.id.clone(), device, self.now());
        self.inner
            .logins
            .prune(self.inner.config.session_ttl, self.now());
        if let Err(error) = session.login(&SessionUser { account, login }).await {
            tracing::error!(%error, "cannot start a session");
            return Err(StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        Ok(())
    }

    /// The logged-in account behind `session`, read fresh.
    async fn current(session: &Session) -> Option<SessionUser> {
        session.user().await
    }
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
fn new_password(password: &str, confirm: &str) -> Result<(), &'static str> {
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
    if Auth::current(&session).await.is_some() {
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
    raw: tower_sessions::Session,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    if !same_origin(&headers) {
        return auth.cross_site();
    }
    let next = safe_next(form.next.as_deref());
    let name = valid_username(&form.username);
    // Unknown names are throttled too, so guessing names costs the same.
    let account_key = Key::Account(name.clone().unwrap_or_else(|| {
        form.username
            .chars()
            .take(64)
            .collect::<String>()
            .to_lowercase()
    }));
    let mut keys = vec![account_key.clone()];
    keys.extend(client.ip.map(Key::client));
    let wait = auth.inner.throttle.wait(&keys, Instant::now());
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
    let account = name.as_deref().and_then(|n| auth.users().by_name(n));
    let stored = account.as_ref().and_then(|a| a.password_hash.clone());
    let (hash, real) = match stored {
        Some(h) => (h, true),
        None => (auth.inner.dummy_hash.clone(), false),
    };
    let right = verify(form.password, hash).await && real;
    let Some(account) = account.filter(|_| right) else {
        auth.inner.throttle.failed(&keys, Instant::now());
        tracing::debug!(client = ?client.ip, "failed login");
        return auth.page(
            StatusCode::UNAUTHORIZED,
            "Log in",
            pages::login(&next, Some(WRONG), false),
        );
    };
    auth.inner.throttle.succeeded(&account_key);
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
    if let Err(resp) = auth.log_in(&session, &raw, account, &headers).await {
        return resp;
    }
    Redirect::to(&next).into_response()
}

async fn logout(State(auth): State<Auth>, session: Session, headers: HeaderMap) -> Response {
    if !same_origin(&headers) {
        return auth.cross_site();
    }
    if let Some(user) = Auth::current(&session).await {
        auth.inner.logins.end(&user.login, &user.account.id);
    }
    if let Err(error) = session.logout().await {
        tracing::error!(%error, "cannot end a session");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    Redirect::to("/login").into_response()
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
    raw: tower_sessions::Session,
    Extension(client): Extension<Client>,
    Path(token): Path<String>,
    headers: HeaderMap,
    Form(form): Form<SetupForm>,
) -> Response {
    if !same_origin(&headers) {
        return auth.cross_site();
    }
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
        Setup::Account(_) => {
            let token = token.clone();
            blocking(move || users.redeem(&token, hashed)).await
        }
    };
    let account = match result {
        Ok(a) => a,
        Err(e) => return again(&e.to_string()),
    };
    if matches!(kind, Setup::FirstAdmin) {
        *auth
            .inner
            .bootstrap
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        tracing::info!(user = %account.id, "first admin created");
    }
    auth.inner.logins.end_all(&account.id);
    if let Err(resp) = auth.log_in(&session, &raw, account, &headers).await {
        return resp;
    }
    Redirect::to("/").into_response()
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
        let handles: Vec<String> = logins.iter().map(|(id, _)| handle(id)).collect();
        let rows: Vec<_> = logins
            .iter()
            .zip(&handles)
            .map(|((id, login), h)| pages::SessionRow {
                handle: h,
                login,
                current: *id == user.login,
            })
            .collect();
        self.page(
            status,
            "Account",
            pages::account(&user.account, &rows, error, notice),
        )
    }
}

/// What the account page calls a session: not its login ID, which is as
/// good as the session itself.
fn handle(login: &str) -> String {
    secret::digest(login)[..16].to_owned()
}

fn to_login(path: &str) -> Response {
    let next: String = form_urlencoded::byte_serialize(path.as_bytes()).collect();
    Redirect::to(&format!("/login?next={next}")).into_response()
}

async fn account_page(State(auth): State<Auth>, session: Session) -> Response {
    match Auth::current(&session).await {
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
    headers: HeaderMap,
    Form(form): Form<EndForm>,
) -> Response {
    if !same_origin(&headers) {
        return auth.cross_site();
    }
    let Some(user) = Auth::current(&session).await else {
        return to_login("/account");
    };
    let target = auth
        .inner
        .logins
        .of(&user.account.id)
        .into_iter()
        .find(|(id, _)| handle(id) == form.session);
    if let Some((login, _)) = target {
        auth.inner.logins.end(&login, &user.account.id);
        if login == user.login {
            let _ = session.logout().await;
            return Redirect::to("/login").into_response();
        }
    }
    Redirect::to("/account").into_response()
}

async fn end_all_sessions(
    State(auth): State<Auth>,
    session: Session,
    headers: HeaderMap,
) -> Response {
    if !same_origin(&headers) {
        return auth.cross_site();
    }
    let Some(user) = Auth::current(&session).await else {
        return to_login("/account");
    };
    let (users, id) = (auth.users().clone(), user.account.id.clone());
    if let Err(e) = blocking(move || users.end_sessions(&id)).await {
        return auth.account_view(
            &user,
            Some(&e.to_string()),
            None,
            StatusCode::INTERNAL_SERVER_ERROR,
        );
    }
    auth.inner.logins.end_all(&user.account.id);
    let _ = session.logout().await;
    Redirect::to("/login").into_response()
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
    raw: tower_sessions::Session,
    headers: HeaderMap,
    Form(form): Form<PasswordForm>,
) -> Response {
    if !same_origin(&headers) {
        return auth.cross_site();
    }
    let Some(user) = Auth::current(&session).await else {
        return to_login("/account");
    };
    let key = Key::Account(user.account.username.clone());
    let wait = auth
        .inner
        .throttle
        .wait(std::slice::from_ref(&key), Instant::now());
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
            .failed(std::slice::from_ref(&key), Instant::now());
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
    let (users, id) = (auth.users().clone(), user.account.id.clone());
    let account = match blocking(move || users.set_password(&id, hashed)).await {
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
    // Every other session ended with the key change; this one goes on.
    auth.inner.logins.end_all(&account.id);
    if let Err(resp) = auth.log_in(&session, &raw, account, &headers).await {
        return resp;
    }
    let Some(user) = Auth::current(&session).await else {
        return to_login("/account");
    };
    auth.account_view(
        &user,
        None,
        Some("Password changed. Your other sessions were logged out."),
        StatusCode::OK,
    )
}

// ---------------------------------------------------------------- admin

impl Auth {
    /// The logged-in admin, or the response to give anyone else: admin
    /// pages don't exist for them.
    pub(crate) async fn admin(&self, session: &Session) -> Result<SessionUser, Response> {
        match Auth::current(session).await {
            Some(u) if u.account.is_admin() => Ok(u),
            _ => Err(self.not_found()),
        }
    }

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

async fn admin_page(State(auth): State<Auth>, session: Session) -> Response {
    match auth.admin(&session).await {
        Ok(me) => auth.admin_view(&me.account, None, None, StatusCode::OK),
        Err(resp) => resp,
    }
}

#[derive(Deserialize)]
struct CreateForm {
    username: String,
    role: String,
}

fn role(s: &str) -> Option<Role> {
    match s {
        "admin" => Some(Role::Admin),
        "user" => Some(Role::User),
        _ => None,
    }
}

async fn admin_create(
    State(auth): State<Auth>,
    session: Session,
    headers: HeaderMap,
    Form(form): Form<CreateForm>,
) -> Response {
    let me = match auth.admin(&session).await {
        Ok(me) => me,
        Err(resp) => return resp,
    };
    if !same_origin(&headers) {
        return auth.cross_site();
    }
    let Some(role) = role(&form.role) else {
        return auth.admin_view(
            &me.account,
            Some("Unknown role."),
            None,
            StatusCode::BAD_REQUEST,
        );
    };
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
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let me = match auth.admin(&session).await {
        Ok(me) => me,
        Err(resp) => return resp,
    };
    if !same_origin(&headers) {
        return auth.cross_site();
    }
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
    role: String,
}

async fn admin_role(
    State(auth): State<Auth>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<RoleForm>,
) -> Response {
    let me = match auth.admin(&session).await {
        Ok(me) => me,
        Err(resp) => return resp,
    };
    if !same_origin(&headers) {
        return auth.cross_site();
    }
    let (Some(id), Some(role)) = (parse_id(&id), role(&form.role)) else {
        return auth.admin_view(
            &me.account,
            Some("Unknown account or role."),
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
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let me = match auth.admin(&session).await {
        Ok(me) => me,
        Err(resp) => return resp,
    };
    if !same_origin(&headers) {
        return auth.cross_site();
    }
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

    fn headers(items: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in items {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn forms_must_come_from_this_site() {
        let host = ("host", "vault.example");
        assert!(same_origin(&headers(&[host])), "no Origin: not a browser");
        assert!(same_origin(&headers(&[
            host,
            ("origin", "https://vault.example")
        ])));
        assert!(same_origin(&headers(&[
            host,
            ("origin", "http://VAULT.example")
        ])));
        assert!(same_origin(&headers(&[
            host,
            ("sec-fetch-site", "same-origin")
        ])));
        for bad in [
            vec![host, ("origin", "https://evil.example")],
            vec![host, ("origin", "null")],
            vec![host, ("origin", "ftp://vault.example")],
            vec![("origin", "https://vault.example")],
            vec![host, ("sec-fetch-site", "cross-site")],
            vec![
                host,
                ("sec-fetch-site", "same-site"),
                ("origin", "https://vault.example"),
            ],
        ] {
            assert!(!same_origin(&headers(&bad)), "{bad:?}");
        }
    }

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
