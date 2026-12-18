//! End-to-end flows through the real layers and routes.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
    response::Response,
    routing::get,
};
use maud::html;
use tower::ServiceExt;
use vaultauth::{Auth, Config, Identity, PasswordLogin, UserId};

struct T {
    _dir: tempfile::TempDir,
    auth: Auth,
    app: Router,
}

fn setup_with(config: Config) -> T {
    let dir = tempfile::tempdir().unwrap();
    let state = statedir::StateDir::open(dir.path()).unwrap();
    let auth = Auth::open(
        &state,
        Config {
            secure_cookie: true,
            ..config
        },
        Arc::new(|title, body| html! { title { (title) } (body) }),
    )
    .unwrap();
    let app = auth.apply(Router::new().route(
        "/whoami",
        get(|who: Identity| async move { format!("{who:?}") }),
    ));
    T {
        _dir: dir,
        auth,
        app,
    }
}

fn setup() -> T {
    setup_with(Config::default())
}

const LOCAL: &str = "127.0.0.1:5555";
const REMOTE: &str = "203.0.113.9:5555";

struct Req {
    method: &'static str,
    uri: String,
    form: Option<String>,
    cookie: Option<String>,
    peer: &'static str,
    origin: Option<&'static str>,
    headers: Vec<(&'static str, &'static str)>,
}

fn req(method: &'static str, uri: &str) -> Req {
    Req {
        method,
        uri: uri.to_owned(),
        form: None,
        cookie: None,
        peer: REMOTE,
        origin: None,
        headers: vec![],
    }
}

impl Req {
    fn form(mut self, pairs: &[(&str, &str)]) -> Req {
        self.form = Some(
            form_urlencoded::Serializer::new(String::new())
                .extend_pairs(pairs)
                .finish(),
        );
        self
    }
    fn cookie(mut self, c: &str) -> Req {
        self.cookie = Some(c.to_owned());
        self
    }
    fn peer(mut self, p: &'static str) -> Req {
        self.peer = p;
        self
    }
    fn origin(mut self, o: &'static str) -> Req {
        self.origin = Some(o);
        self
    }
    fn header(mut self, k: &'static str, v: &'static str) -> Req {
        self.headers.push((k, v));
        self
    }
}

async fn send(t: &T, r: Req) -> (StatusCode, String, Response<()>) {
    let mut b = Request::builder()
        .method(r.method)
        .uri(&r.uri)
        .header(header::HOST, "vault.example")
        .header(
            header::USER_AGENT,
            "Mozilla/5.0 (X11; Linux x86_64) Firefox/146.0",
        );
    if r.form.is_some() {
        b = b.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    }
    if let Some(c) = &r.cookie {
        b = b.header(header::COOKIE, c);
    }
    if let Some(o) = r.origin {
        b = b.header(header::ORIGIN, o);
    }
    for (k, v) in r.headers {
        b = b.header(k, v);
    }
    let mut request = b.body(Body::from(r.form.unwrap_or_default())).unwrap();
    let peer: SocketAddr = r.peer.parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    let resp = t.app.clone().oneshot(request).await.unwrap();
    let (parts, body) = resp.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (
        parts.status,
        String::from_utf8_lossy(&body).into_owned(),
        Response::from_parts(parts, ()),
    )
}

/// `name=value` of the session cookie a response sets.
fn session_cookie(resp: &Response<()>) -> Option<String> {
    resp.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with(vaultauth::COOKIE) && !v.contains("Max-Age=0"))
        .map(|v| v.split(';').next().unwrap().to_owned())
}

fn location(resp: &Response<()>) -> &str {
    resp.headers()
        .get(header::LOCATION)
        .map_or("", |v| v.to_str().unwrap())
}

async fn whoami(t: &T, cookie: &str) -> String {
    send(t, req("GET", "/whoami").cookie(cookie)).await.1
}

const PW: &str = "correct horse";

/// Makes the first admin through the local bootstrap link; returns the
/// session cookie.
async fn first_admin(t: &T) -> String {
    let token = t.auth.bootstrap_token().unwrap();
    let (status, _, resp) = send(
        t,
        req("POST", &format!("/setup/{token}")).peer(LOCAL).form(&[
            ("username", "Aya"),
            ("password", PW),
            ("confirm", PW),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    session_cookie(&resp).unwrap()
}

async fn login(t: &T, user: &str, pw: &str) -> (StatusCode, Option<String>, String) {
    let (status, body, resp) = send(
        t,
        req("POST", "/login").form(&[("username", user), ("password", pw), ("next", "/whoami")]),
    )
    .await;
    (status, session_cookie(&resp), body)
}

/// Creates an account as `admin` and returns its setup link path.
async fn create(t: &T, admin: &str, name: &str, role: &str) -> String {
    let (status, body, _) = send(
        t,
        req("POST", "/admin/users")
            .cookie(admin)
            .form(&[("username", name), ("role", role)]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let start = body.find("/setup/").unwrap();
    let end = start + body[start..].find('"').unwrap();
    body[start..end].to_owned()
}

/// Makes a user with a password; returns its session cookie.
async fn user(t: &T, admin: &str, name: &str, role: &str) -> String {
    let link = create(t, admin, name, role).await;
    let (status, _, resp) = send(
        t,
        req("POST", &link).form(&[("password", PW), ("confirm", PW)]),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    session_cookie(&resp).unwrap()
}

#[tokio::test]
async fn strangers_are_strangers() {
    let t = setup();
    let (status, body, _) = send(&t, req("GET", "/whoami")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "Stranger");
    // A made-up cookie is no session.
    let (_, body, _) = send(
        &t,
        req("GET", "/whoami").cookie(&format!("{}=AAAAAAAAAAAAAAAAAAAAAA", vaultauth::COOKIE)),
    )
    .await;
    assert_eq!(body, "Stranger");
}

#[tokio::test]
async fn the_first_admin_link_only_works_locally_and_once() {
    let t = setup();
    let token = t.auth.bootstrap_token().unwrap();
    let path = format!("/setup/{token}");
    for r in [
        req("GET", &path),
        req("GET", &path)
            .peer(LOCAL)
            .header("x-forwarded-for", "203.0.113.1"),
        req("GET", &path)
            .peer(LOCAL)
            .header("forwarded", "for=203.0.113.1"),
    ] {
        assert_eq!(send(&t, r).await.0, StatusCode::NOT_FOUND);
    }
    let (status, body, _) = send(&t, req("GET", &path).peer(LOCAL)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Create the first admin"), "{body}");

    // Mismatched passwords and bad names are refused.
    let (status, _, _) = send(
        &t,
        req("POST", &path).peer(LOCAL).form(&[
            ("username", "aya"),
            ("password", PW),
            ("confirm", "other pass"),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = send(
        &t,
        req("POST", &path).peer(LOCAL).form(&[
            ("username", "a b"),
            ("password", PW),
            ("confirm", PW),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(t.auth.users().is_empty());

    let cookie = first_admin(&t).await;
    let me = whoami(&t, &cookie).await;
    assert!(me.contains("admin: true"), "{me}");
    assert!(t.auth.bootstrap_token().is_none());
    assert_eq!(
        send(&t, req("GET", &path).peer(LOCAL)).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_session_cookie_is_locked_down() {
    let t = setup();
    let token = t.auth.bootstrap_token().unwrap();
    let (_, _, resp) = send(
        &t,
        req("POST", &format!("/setup/{token}")).peer(LOCAL).form(&[
            ("username", "aya"),
            ("password", PW),
            ("confirm", PW),
        ]),
    )
    .await;
    let set = resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap();
    for attr in ["HttpOnly", "SameSite=Lax", "Secure", "Path=/", "Max-Age="] {
        assert!(set.contains(attr), "{attr} missing: {set}");
    }
}

#[tokio::test]
async fn login_logout_and_wrong_passwords() {
    let t = setup();
    let _admin = first_admin(&t).await;

    let (status, cookie, body) = login(&t, "nobody", PW).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(cookie.is_none());
    let unknown = body;
    let (status, _, wrong) = login(&t, "aya", "wrong password").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        unknown, wrong,
        "an unknown name and a wrong password look alike"
    );

    let (status, cookie, _) = login(&t, "AYA", PW).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cookie = cookie.unwrap();
    assert!(whoami(&t, &cookie).await.contains("User"));

    let (status, _, resp) = send(&t, req("POST", "/logout").cookie(&cookie)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location(&resp), "/login");
    assert_eq!(
        whoami(&t, &cookie).await,
        "Stranger",
        "the old cookie is dead"
    );
}

#[tokio::test]
async fn logging_in_always_starts_a_new_session_id() {
    let t = setup();
    let admin = first_admin(&t).await;
    let _ = user(&t, &admin, "bea", "user").await;
    // Someone plants their own logged-in session cookie in a browser; the
    // owner of the browser then logs in as themselves.
    let (_, planted, _) = login(&t, "bea", PW).await;
    let planted = planted.unwrap();
    let (status, _, resp) = send(
        &t,
        req("POST", "/login")
            .cookie(&planted)
            .form(&[("username", "aya"), ("password", PW)]),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let fresh = session_cookie(&resp).unwrap();
    assert_ne!(fresh, planted);
    assert!(whoami(&t, &fresh).await.contains("admin: true"));
    assert_eq!(
        whoami(&t, &planted).await,
        "Stranger",
        "the planted ID learned nothing"
    );
}

#[tokio::test]
async fn login_redirects_only_within_the_site() {
    let t = setup();
    first_admin(&t).await;
    for (next, to) in [
        ("/pro/x", "/pro/x"),
        ("https://evil.example", "/"),
        ("//evil.example", "/"),
    ] {
        let (_, _, resp) = send(
            &t,
            req("POST", "/login").form(&[("username", "aya"), ("password", PW), ("next", next)]),
        )
        .await;
        assert_eq!(location(&resp), to, "{next}");
    }
}

#[tokio::test]
async fn cross_site_forms_are_refused() {
    let t = setup();
    first_admin(&t).await;
    let (status, _, resp) = send(
        &t,
        req("POST", "/login")
            .origin("https://evil.example")
            .form(&[("username", "aya"), ("password", PW)]),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(session_cookie(&resp).is_none());
    let (status, _, _) = send(
        &t,
        req("POST", "/login")
            .header("sec-fetch-site", "cross-site")
            .form(&[("username", "aya"), ("password", PW)]),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = send(
        &t,
        req("POST", "/login")
            .origin("http://vault.example")
            .form(&[("username", "aya"), ("password", PW)]),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn failures_slow_down_further_attempts() {
    let t = setup();
    first_admin(&t).await;
    for _ in 0..4 {
        assert_eq!(
            login(&t, "aya", "wrong password").await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    // Even the right password waits now: no oracle while throttled.
    let (status, cookie, body) = login(&t, "aya", PW).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(cookie.is_none());
    assert!(body.contains("Try again in"));
}

#[tokio::test]
async fn admins_make_accounts_with_one_time_links() {
    let t = setup();
    let admin = first_admin(&t).await;
    let link = create(&t, &admin, "Bea", "user").await;
    let (status, body, _) = send(&t, req("GET", &link)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("bea"));
    let (status, _, resp) = send(
        &t,
        req("POST", &link).form(&[("password", PW), ("confirm", PW)]),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let bea = session_cookie(&resp).unwrap();
    let me = whoami(&t, &bea).await;
    assert!(me.contains("admin: false"), "{me}");
    // Used up.
    assert_eq!(send(&t, req("GET", &link)).await.0, StatusCode::NOT_FOUND);
    // A taken name is refused.
    let (status, _, _) = send(
        &t,
        req("POST", "/admin/users")
            .cookie(&admin)
            .form(&[("username", "BEA"), ("role", "user")]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(login(&t, "bea", PW).await.1.is_some());
}

#[tokio::test]
async fn admin_pages_do_not_exist_for_others() {
    let t = setup();
    let admin = first_admin(&t).await;
    let bea = user(&t, &admin, "bea", "user").await;
    for cookie in [None, Some(bea.as_str())] {
        let mut r = req("GET", "/admin/users");
        if let Some(c) = cookie {
            r = r.cookie(c);
        }
        assert_eq!(send(&t, r).await.0, StatusCode::NOT_FOUND);
        let mut r = req("POST", "/admin/users").form(&[("username", "eve"), ("role", "admin")]);
        if let Some(c) = cookie {
            r = r.cookie(c);
        }
        assert_eq!(send(&t, r).await.0, StatusCode::NOT_FOUND);
    }
    assert!(t.auth.users().by_name("eve").is_none());
    assert_eq!(
        send(&t, req("GET", "/admin/users").cookie(&admin)).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn role_changes_and_removal_take_effect_at_once() {
    let t = setup();
    let admin = first_admin(&t).await;
    let bea = user(&t, &admin, "bea", "user").await;
    let id = t.auth.users().by_name("bea").unwrap().id;

    let removed = Arc::new(Mutex::new(Vec::<UserId>::new()));
    let seen = Arc::clone(&removed);
    t.auth
        .on_account_removed(move |id| seen.lock().unwrap().push(id.clone()));

    let (status, _, _) = send(
        &t,
        req("POST", &format!("/admin/users/{id}/role"))
            .cookie(&admin)
            .form(&[("role", "admin")]),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(whoami(&t, &bea).await.contains("admin: true"));

    let (status, _, _) = send(
        &t,
        req("POST", &format!("/admin/users/{id}/remove")).cookie(&admin),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(whoami(&t, &bea).await, "Stranger");
    assert_eq!(*removed.lock().unwrap(), vec![id]);

    // The last admin stays.
    let aya = t.auth.users().by_name("aya").unwrap().id;
    let (status, body, _) = send(
        &t,
        req("POST", &format!("/admin/users/{aya}/remove")).cookie(&admin),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("last admin"), "{body}");
}

#[tokio::test]
async fn a_reset_link_keeps_the_old_password_until_used_then_ends_sessions() {
    let t = setup();
    let admin = first_admin(&t).await;
    let bea = user(&t, &admin, "bea", "user").await;
    let id = t.auth.users().by_name("bea").unwrap().id;
    let (status, body, _) = send(
        &t,
        req("POST", &format!("/admin/users/{id}/reset")).cookie(&admin),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(whoami(&t, &bea).await.contains("User"), "still logged in");
    let start = body.find("/setup/").unwrap();
    let link = &body[start..start + body[start..].find('"').unwrap()];
    let new = "another password";
    send(
        &t,
        req("POST", link).form(&[("password", new), ("confirm", new)]),
    )
    .await;
    assert_eq!(whoami(&t, &bea).await, "Stranger");
    assert!(login(&t, "bea", PW).await.1.is_none());
    assert!(login(&t, "bea", new).await.1.is_some());
}

#[tokio::test]
async fn sessions_can_be_listed_and_ended() {
    let t = setup();
    let first = first_admin(&t).await;
    let (_, second, _) = login(&t, "aya", PW).await;
    let second = second.unwrap();
    let (status, page, _) = send(&t, req("GET", "/account").cookie(&first)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Firefox on Linux"), "{page}");
    assert_eq!(page.matches("name=\"session\"").count(), 2);
    assert!(!page.contains("203.0.113"), "no IP addresses");

    // End the other one by its handle.
    let marker = "name=\"session\" value=\"";
    let other = page
        .split("<tr>")
        .find(|row| row.contains(marker) && !row.contains("(this one)"))
        .map(|row| {
            let s = &row[row.find(marker).unwrap() + marker.len()..];
            s[..s.find('"').unwrap()].to_owned()
        })
        .unwrap();
    let other = other.as_str();
    send(
        &t,
        req("POST", "/account/sessions/end")
            .cookie(&first)
            .form(&[("session", other)]),
    )
    .await;
    assert_eq!(whoami(&t, &second).await, "Stranger");
    assert!(whoami(&t, &first).await.contains("User"));

    // Everywhere.
    let (_, third, _) = login(&t, "aya", PW).await;
    send(&t, req("POST", "/account/sessions/end-all").cookie(&first)).await;
    assert_eq!(whoami(&t, &first).await, "Stranger");
    assert_eq!(whoami(&t, &third.unwrap()).await, "Stranger");
}

#[tokio::test]
async fn changing_the_password_ends_the_other_sessions() {
    let t = setup();
    let first = first_admin(&t).await;
    let (_, second, _) = login(&t, "aya", PW).await;
    let new = "a brand new one";
    let (status, _, _) = send(
        &t,
        req("POST", "/account/password").cookie(&first).form(&[
            ("current", "nope nope"),
            ("password", new),
            ("confirm", new),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body, resp) = send(
        &t,
        req("POST", "/account/password").cookie(&first).form(&[
            ("current", PW),
            ("password", new),
            ("confirm", new),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first = session_cookie(&resp).unwrap_or(first);
    assert!(
        whoami(&t, &first).await.contains("User"),
        "this session goes on"
    );
    assert_eq!(whoami(&t, &second.unwrap()).await, "Stranger");
    assert!(login(&t, "aya", PW).await.1.is_none());
    assert!(login(&t, "aya", new).await.1.is_some());
}

#[tokio::test]
async fn password_login_can_be_limited_to_admins() {
    let t = setup_with(Config {
        password_login: PasswordLogin::Admins,
        ..Config::default()
    });
    let admin = first_admin(&t).await;
    let _ = user(&t, &admin, "bea", "user").await;
    let (status, cookie, _) = login(&t, "bea", PW).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(cookie.is_none());
    assert!(login(&t, "aya", PW).await.1.is_some());
}

#[tokio::test]
async fn pages_are_never_stored() {
    let t = setup();
    let (_, _, resp) = send(&t, req("GET", "/login")).await;
    assert_eq!(
        resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
}

#[tokio::test]
async fn accounts_survive_a_restart_but_sessions_do_not() {
    let dir = tempfile::tempdir().unwrap();
    let make = || {
        let state = statedir::StateDir::open(dir.path()).unwrap();
        let auth = Auth::open(&state, Config::default(), Arc::new(|_, b| b)).unwrap();
        let app = auth.apply(Router::new().route(
            "/whoami",
            get(|who: Identity| async move { format!("{who:?}") }),
        ));
        (state, auth, app)
    };
    let (state, auth, app) = make();
    let t = T {
        _dir: tempfile::tempdir().unwrap(),
        auth,
        app,
    };
    let cookie = first_admin(&t).await;
    drop((t, state));
    let (_state, auth, app) = make();
    let t = T {
        _dir: tempfile::tempdir().unwrap(),
        auth,
        app,
    };
    assert!(t.auth.bootstrap_token().is_none());
    assert_eq!(whoami(&t, &cookie).await, "Stranger");
    assert!(login(&t, "aya", PW).await.1.is_some());
}
