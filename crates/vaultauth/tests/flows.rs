//! End-to-end flows through the real layers and routes.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    extract::ConnectInfo,
    http::{Method, StatusCode, header},
    routing::get,
};
use maud::html;
use vaultauth::{Auth, Config, Identity, PasswordLogin, UserId};
use vaulttest::{Req, Resp};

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

/// A request from `REMOTE` in Firefox, the way the server passes it on.
fn req(t: &T, method: Method, uri: &str) -> Req {
    Req::new(t.app.clone(), method, uri)
        .header(header::HOST, "vault.example")
        .header(
            header::USER_AGENT,
            "Mozilla/5.0 (X11; Linux x86_64) Firefox/146.0",
        )
        .peer(REMOTE)
}

trait Flow {
    fn peer(self, peer: &str) -> Self;
    fn fields(self, pairs: &[(&str, &str)]) -> Self;
}

impl Flow for Req {
    fn peer(self, peer: &str) -> Req {
        self.extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
    }

    fn fields(self, pairs: &[(&str, &str)]) -> Req {
        self.form(
            &form_urlencoded::Serializer::new(String::new())
                .extend_pairs(pairs)
                .finish(),
        )
    }
}

/// `name=value` of the session cookie a response sets.
fn session_cookie(resp: &Resp) -> Option<String> {
    resp.headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with(vaultauth::COOKIE) && !v.contains("Max-Age=0"))
        .map(|v| v.split(';').next().unwrap().to_owned())
}

async fn whoami(t: &T, cookie: &str) -> String {
    req(t, Method::GET, "/whoami")
        .cookie(cookie)
        .send()
        .await
        .body
}

const PW: &str = "correct horse";

/// Makes the first admin through the local bootstrap link; returns the
/// session cookie.
async fn first_admin(t: &T) -> String {
    let token = t.auth.bootstrap_token().unwrap();
    let resp = req(t, Method::POST, &format!("/setup/{token}"))
        .peer(LOCAL)
        .fields(&[("username", "Aya"), ("password", PW), ("confirm", PW)])
        .send()
        .await;
    let status = resp.status;
    assert_eq!(status, StatusCode::SEE_OTHER);
    session_cookie(&resp).unwrap()
}

async fn login(t: &T, user: &str, pw: &str) -> (StatusCode, Option<String>, String) {
    let resp = req(t, Method::POST, "/login")
        .fields(&[("username", user), ("password", pw), ("next", "/whoami")])
        .send()
        .await;
    (resp.status, session_cookie(&resp), resp.body.clone())
}

/// Creates an account as `admin` and returns its setup link path.
async fn create(t: &T, admin: &str, name: &str, role: &str) -> String {
    let Resp { status, body, .. } = req(t, Method::POST, "/admin/users")
        .cookie(admin)
        .fields(&[("username", name), ("role", role)])
        .send()
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let start = body.find("/setup/").unwrap();
    let end = start + body[start..].find('"').unwrap();
    body[start..end].to_owned()
}

/// Makes a user with a password; returns its session cookie.
async fn user(t: &T, admin: &str, name: &str, role: &str) -> String {
    let link = create(t, admin, name, role).await;
    let resp = req(t, Method::POST, &link)
        .fields(&[("password", PW), ("confirm", PW)])
        .send()
        .await;
    let status = resp.status;
    assert_eq!(status, StatusCode::SEE_OTHER);
    session_cookie(&resp).unwrap()
}

#[tokio::test]
async fn strangers_are_strangers() {
    let t = setup();
    let Resp { status, body, .. } = req(&t, Method::GET, "/whoami").send().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "Stranger");
    // A made-up cookie is no session.
    let Resp { body, .. } = req(&t, Method::GET, "/whoami")
        .cookie(&format!("{}=AAAAAAAAAAAAAAAAAAAAAA", vaultauth::COOKIE))
        .send()
        .await;
    assert_eq!(body, "Stranger");
}

#[tokio::test]
async fn the_first_admin_link_only_works_locally_and_once() {
    let t = setup();
    let token = t.auth.bootstrap_token().unwrap();
    let path = format!("/setup/{token}");
    for r in [
        req(&t, Method::GET, &path),
        req(&t, Method::GET, &path)
            .peer(LOCAL)
            .header("x-forwarded-for", "203.0.113.1"),
        req(&t, Method::GET, &path)
            .peer(LOCAL)
            .header("forwarded", "for=203.0.113.1"),
    ] {
        assert_eq!(r.send().await.status, StatusCode::NOT_FOUND);
    }
    let Resp { status, body, .. } = req(&t, Method::GET, &path).peer(LOCAL).send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Create the first admin"), "{body}");

    // Mismatched passwords and bad names are refused.
    let Resp { status, .. } = req(&t, Method::POST, &path)
        .peer(LOCAL)
        .fields(&[
            ("username", "aya"),
            ("password", PW),
            ("confirm", "other pass"),
        ])
        .send()
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let Resp { status, .. } = req(&t, Method::POST, &path)
        .peer(LOCAL)
        .fields(&[("username", "a b"), ("password", PW), ("confirm", PW)])
        .send()
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(t.auth.users().is_empty());

    let cookie = first_admin(&t).await;
    let me = whoami(&t, &cookie).await;
    assert!(me.contains("admin: true"), "{me}");
    assert!(t.auth.bootstrap_token().is_none());
    assert_eq!(
        req(&t, Method::GET, &path).peer(LOCAL).send().await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_session_cookie_is_locked_down() {
    let t = setup();
    let token = t.auth.bootstrap_token().unwrap();
    let resp = req(&t, Method::POST, &format!("/setup/{token}"))
        .peer(LOCAL)
        .fields(&[("username", "aya"), ("password", PW), ("confirm", PW)])
        .send()
        .await;
    let set = resp
        .headers
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap();
    for attr in ["HttpOnly", "SameSite=Lax", "Secure", "Path=/", "Max-Age="] {
        assert!(set.contains(attr), "{attr} missing: {set}");
    }
    // `__Host-`: only this host, over HTTPS, so no subdomain can plant one.
    assert!(set.starts_with("__Host-lewdex_session="), "{set}");
    assert!(!set.contains("Domain"), "{set}");
    // Not past the absolute lifetime, even for a short one.
    assert!(set.contains("Max-Age=2592000"), "SESSION_TTL: {set}");
}

#[tokio::test]
async fn sessions_end_at_the_absolute_lifetime_however_used() {
    let clock = Arc::new(vaultauth::ManualClock::at_secs(1_000_000));
    let hour = std::time::Duration::from_secs(3600);
    let t = setup_with(Config {
        clock: Arc::<vaultauth::ManualClock>::clone(&clock),
        session_ttl: hour,
        absolute_session_ttl: 3 * hour,
        ..Config::default()
    });
    let cookie = first_admin(&t).await;
    for _ in 0..5 {
        clock.advance(hour / 2);
        assert!(whoami(&t, &cookie).await.contains("User"), "in use");
    }
    // 2.5 h in: renewed only up to the absolute end, half an hour away.
    clock.advance(std::time::Duration::from_secs(120));
    let resp = req(&t, Method::GET, "/whoami").cookie(&cookie).send().await;
    let set = resp.set_cookie(vaultauth::COOKIE).expect("renewed");
    assert!(set.contains("Max-Age=1680"), "{set}");
    clock.advance(hour / 2);
    assert_eq!(whoami(&t, &cookie).await, "Stranger");
    // A fresh login starts the count again.
    assert!(login(&t, "aya", PW).await.1.is_some());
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

    let resp = req(&t, Method::POST, "/logout")
        .cookie(&cookie)
        .send()
        .await;
    let status = resp.status;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location.as_deref().unwrap_or(""), "/login");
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
    let resp = req(&t, Method::POST, "/login")
        .cookie(&planted)
        .fields(&[("username", "aya"), ("password", PW)])
        .send()
        .await;
    let status = resp.status;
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
        let resp = req(&t, Method::POST, "/login")
            .fields(&[("username", "aya"), ("password", PW), ("next", next)])
            .send()
            .await;
        assert_eq!(resp.location.as_deref().unwrap_or(""), to, "{next}");
    }
}

#[tokio::test]
async fn cross_site_forms_are_refused() {
    let t = setup();
    first_admin(&t).await;
    let resp = req(&t, Method::POST, "/login")
        .header(header::ORIGIN, "https://evil.example")
        .fields(&[("username", "aya"), ("password", PW)])
        .send()
        .await;
    let status = resp.status;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(session_cookie(&resp).is_none());
    let Resp { status, .. } = req(&t, Method::POST, "/login")
        .header("sec-fetch-site", "cross-site")
        .fields(&[("username", "aya"), ("password", PW)])
        .send()
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let Resp { status, .. } = req(&t, Method::POST, "/login")
        .header(header::ORIGIN, "http://vault.example")
        .fields(&[("username", "aya"), ("password", PW)])
        .send()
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

/// A login attempt on `user` from `peer`, with `cookie` if any.
async fn login_from(t: &T, peer: &str, cookie: Option<&str>, user: &str, pw: &str) -> StatusCode {
    let mut r = req(t, Method::POST, "/login").peer(peer);
    if let Some(c) = cookie {
        r = r.cookie(c);
    }
    r.fields(&[("username", user), ("password", pw)])
        .send()
        .await
        .status
}

#[tokio::test]
async fn failures_from_elsewhere_never_block_the_right_password() {
    let t = setup();
    first_admin(&t).await;
    // The audit's reproduction: eight addresses fail, a ninth logs in.
    for i in 1..=8 {
        let peer = format!("198.51.100.{i}:5555");
        let status = login_from(&t, &peer, None, "aya", "wrong password").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{peer}");
    }
    let status = login_from(&t, "198.51.100.9:5555", None, "aya", PW).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    // So does a flood from one address: it only slows that address.
    for _ in 0..8 {
        login_from(&t, "198.51.100.10:5555", None, "aya", "wrong password").await;
    }
    let status = login_from(&t, "198.51.100.10:5555", None, "aya", PW).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(login(&t, "aya", PW).await.0, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn past_the_account_ceiling_only_known_devices_log_in() {
    let t = setup_with(Config {
        login_failures_per_hour: 5,
        ..Config::default()
    });
    let admin = first_admin(&t).await;
    let _ = user(&t, &admin, "bea", "user").await;
    // A browser that logged in before has a known device cookie.
    let resp = req(&t, Method::POST, "/login")
        .fields(&[("username", "aya"), ("password", PW)])
        .send()
        .await;
    let device = resp
        .cookie(vaultauth::DEVICE_COOKIE)
        .expect("a device cookie");
    let bea_device = req(&t, Method::POST, "/login")
        .fields(&[("username", "bea"), ("password", PW)])
        .send()
        .await
        .cookie(vaultauth::DEVICE_COOKIE)
        .unwrap();
    for i in 1..=5 {
        let peer = format!("198.51.100.{i}:5555");
        login_from(&t, &peer, None, "aya", "wrong password").await;
    }
    let fresh = "198.51.100.20:5555";
    assert_eq!(
        login_from(&t, fresh, None, "aya", PW).await,
        StatusCode::TOO_MANY_REQUESTS,
        "over the ceiling"
    );
    assert_eq!(
        login_from(&t, fresh, Some(&bea_device), "aya", PW).await,
        StatusCode::TOO_MANY_REQUESTS,
        "another account's device cookie doesn't count"
    );
    let forged = format!("{}x", device);
    assert_eq!(
        login_from(&t, fresh, Some(&forged), "aya", PW).await,
        StatusCode::TOO_MANY_REQUESTS,
        "a forged one doesn't either"
    );
    assert_eq!(
        login_from(&t, fresh, Some(&device), "aya", PW).await,
        StatusCode::SEE_OTHER,
        "the known device gets in, from anywhere"
    );
    assert_eq!(
        login_from(&t, fresh, None, "bea", PW).await,
        StatusCode::SEE_OTHER,
        "other accounts are untouched"
    );
}

#[tokio::test]
async fn admins_make_accounts_with_one_time_links() {
    let t = setup();
    let admin = first_admin(&t).await;
    let link = create(&t, &admin, "Bea", "user").await;
    let Resp { status, body, .. } = req(&t, Method::GET, &link).send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("bea"));
    let resp = req(&t, Method::POST, &link)
        .fields(&[("password", PW), ("confirm", PW)])
        .send()
        .await;
    let status = resp.status;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let bea = session_cookie(&resp).unwrap();
    let me = whoami(&t, &bea).await;
    assert!(me.contains("admin: false"), "{me}");
    // Used up.
    assert_eq!(
        req(&t, Method::GET, &link).send().await.status,
        StatusCode::NOT_FOUND
    );
    // A taken name is refused.
    let Resp { status, .. } = req(&t, Method::POST, "/admin/users")
        .cookie(&admin)
        .fields(&[("username", "BEA"), ("role", "user")])
        .send()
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
        let mut r = req(&t, Method::GET, "/admin/users");
        if let Some(c) = cookie {
            r = r.cookie(c);
        }
        assert_eq!(r.send().await.status, StatusCode::NOT_FOUND);
        let mut r =
            req(&t, Method::POST, "/admin/users").fields(&[("username", "eve"), ("role", "admin")]);
        if let Some(c) = cookie {
            r = r.cookie(c);
        }
        assert_eq!(r.send().await.status, StatusCode::NOT_FOUND);
    }
    assert!(t.auth.users().by_name("eve").is_none());
    assert_eq!(
        req(&t, Method::GET, "/admin/users")
            .cookie(&admin)
            .send()
            .await
            .status,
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

    let Resp { status, .. } = req(&t, Method::POST, &format!("/admin/users/{id}/role"))
        .cookie(&admin)
        .fields(&[("role", "admin")])
        .send()
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(whoami(&t, &bea).await.contains("admin: true"));

    let Resp { status, .. } = req(&t, Method::POST, &format!("/admin/users/{id}/remove"))
        .cookie(&admin)
        .send()
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(whoami(&t, &bea).await, "Stranger");
    assert_eq!(*removed.lock().unwrap(), vec![id]);

    // The last admin stays.
    let aya = t.auth.users().by_name("aya").unwrap().id;
    let Resp { status, body, .. } = req(&t, Method::POST, &format!("/admin/users/{aya}/remove"))
        .cookie(&admin)
        .send()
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
    let Resp { status, body, .. } = req(&t, Method::POST, &format!("/admin/users/{id}/reset"))
        .cookie(&admin)
        .send()
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(whoami(&t, &bea).await.contains("User"), "still logged in");
    let start = body.find("/setup/").unwrap();
    let link = &body[start..start + body[start..].find('"').unwrap()];
    let new = "another password";
    req(&t, Method::POST, link)
        .fields(&[("password", new), ("confirm", new)])
        .send()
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
    let Resp {
        status, body: page, ..
    } = req(&t, Method::GET, "/account").cookie(&first).send().await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Firefox on Linux"), "{page}");
    assert_eq!(page.matches("name=\"session\"").count(), 2);
    assert!(!page.contains("203.0.113"), "no IP addresses");

    // End the other one by its handle.
    let marker = "name=\"session\" value=\"";
    let other = page
        .split("<li>")
        .find(|row| row.contains(marker) && !row.contains("(this one)"))
        .map(|row| {
            let s = &row[row.find(marker).unwrap() + marker.len()..];
            s[..s.find('"').unwrap()].to_owned()
        })
        .unwrap();
    let other = other.as_str();
    req(&t, Method::POST, "/account/sessions/end")
        .cookie(&first)
        .fields(&[("session", other)])
        .send()
        .await;
    assert_eq!(whoami(&t, &second).await, "Stranger");
    assert!(whoami(&t, &first).await.contains("User"));

    // Everywhere.
    let (_, third, _) = login(&t, "aya", PW).await;
    req(&t, Method::POST, "/account/sessions/end-all")
        .cookie(&first)
        .send()
        .await;
    assert_eq!(whoami(&t, &first).await, "Stranger");
    assert_eq!(whoami(&t, &third.unwrap()).await, "Stranger");
}

#[tokio::test]
async fn changing_the_password_ends_the_other_sessions() {
    let t = setup();
    let first = first_admin(&t).await;
    let (_, second, _) = login(&t, "aya", PW).await;
    let new = "a brand new one";
    let Resp { status, .. } = req(&t, Method::POST, "/account/password")
        .cookie(&first)
        .fields(&[
            ("current", "nope nope"),
            ("password", new),
            ("confirm", new),
        ])
        .send()
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let resp = req(&t, Method::POST, "/account/password")
        .cookie(&first)
        .fields(&[("current", PW), ("password", new), ("confirm", new)])
        .send()
        .await;
    let status = resp.status;
    let body = &resp.body;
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
async fn shared_links_end_with_revoke_logout_everywhere_and_a_new_password() {
    let t = setup();
    let mut cookie = first_admin(&t).await;
    let id = t.auth.users().by_name("aya").unwrap().id;
    let links = t.auth.media_links();
    assert_eq!(
        links.ttl(),
        std::time::Duration::from_secs(24 * 60 * 60),
        "MEDIA_LINK_TTL defaults to a day"
    );
    let new = "a brand new one";
    for (path, fields) in [
        ("/account/links/revoke", vec![]),
        (
            "/account/password",
            vec![("current", PW), ("password", new), ("confirm", new)],
        ),
        ("/account/sessions/end-all", vec![]),
    ] {
        let q = links.mint("a.mp4", &id).query;
        assert_eq!(links.verify("a.mp4", &q), Some(id.clone()));
        let resp = req(&t, Method::POST, path)
            .cookie(&cookie)
            .fields(&fields)
            .send()
            .await;
        assert!(
            resp.status.is_success() || resp.status.is_redirection(),
            "{path}"
        );
        assert_eq!(links.verify("a.mp4", &q), None, "{path}");
        cookie = session_cookie(&resp).unwrap_or(cookie);
    }
    let Resp { body, .. } = req(&t, Method::GET, "/account")
        .cookie(&login(&t, "aya", new).await.1.unwrap())
        .send()
        .await;
    assert!(body.contains("Revoke my shared links"), "{body}");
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
    let resp = req(&t, Method::GET, "/login").send().await;
    assert_eq!(resp.headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
}

#[tokio::test]
async fn accounts_and_sessions_survive_a_restart() {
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
    let (state, auth, app) = make();
    let t = T {
        _dir: tempfile::tempdir().unwrap(),
        auth,
        app,
    };
    assert!(t.auth.bootstrap_token().is_none());
    assert!(whoami(&t, &cookie).await.contains("admin: true"));
    req(&t, Method::POST, "/logout")
        .cookie(&cookie)
        .send()
        .await;
    let cookie2 = login(&t, "aya", PW).await.1.unwrap();
    drop((t, state));
    let (_state, auth, app) = make();
    let t = T {
        _dir: tempfile::tempdir().unwrap(),
        auth,
        app,
    };
    assert_eq!(whoami(&t, &cookie).await, "Stranger", "a logout lasts");
    assert!(whoami(&t, &cookie2).await.contains("admin: true"));
}

#[tokio::test]
async fn a_cookie_from_before_login_is_never_the_session() {
    let t = setup();
    let admin = first_admin(&t).await;
    // A cookie the browser already had: one made up, and one from a
    // session that has since ended.
    let made_up = format!("{}=planted-before-login", vaultauth::COOKIE);
    let ended = admin.clone();
    req(&t, Method::POST, "/logout").cookie(&ended).send().await;
    for before in [made_up, ended] {
        let resp = req(&t, Method::POST, "/login")
            .cookie(&before)
            .fields(&[("username", "aya"), ("password", PW)])
            .send()
            .await;
        let after = session_cookie(&resp).unwrap();
        assert_ne!(after, before);
        assert!(whoami(&t, &after).await.contains("admin: true"));
        assert_eq!(whoami(&t, &before).await, "Stranger", "{before}");
    }
}

#[tokio::test]
async fn sessions_end_after_the_lifetime_idle_and_renew_while_used() {
    let clock = Arc::new(vaultauth::ManualClock::at_secs(1_000_000));
    let ttl = std::time::Duration::from_secs(3600);
    let t = setup_with(Config {
        clock: Arc::<vaultauth::ManualClock>::clone(&clock),
        session_ttl: ttl,
        ..Config::default()
    });
    let cookie = first_admin(&t).await;

    // In use: every so often the cookie's lifetime is renewed.
    clock.advance(std::time::Duration::from_secs(1800));
    let resp = req(&t, Method::GET, "/whoami").cookie(&cookie).send().await;
    assert!(resp.body.contains("User"));
    assert_eq!(session_cookie(&resp).as_deref(), Some(cookie.as_str()));
    let resp = req(&t, Method::GET, "/whoami").cookie(&cookie).send().await;
    assert_eq!(session_cookie(&resp), None, "not on every request");

    // Idle for longer than the lifetime: over.
    clock.advance(ttl + std::time::Duration::from_secs(1));
    assert_eq!(whoami(&t, &cookie).await, "Stranger");
}

fn with_token(t: &T, method: Method, uri: &str, token: &str) -> Req {
    req(t, method, uri).header(header::AUTHORIZATION, format!("Bearer {token}"))
}

/// Makes an app token on the account page, as its user would.
async fn app_token(t: &T, session: &str) -> String {
    let resp = req(t, Method::POST, "/account/tokens")
        .cookie(session)
        .fields(&[("label", "Phone"), ("days", "0")])
        .send()
        .await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    let start = resp.body.find("value=\"").unwrap() + "value=\"".len();
    let end = start + resp.body[start..].find('"').unwrap();
    resp.body[start..end].to_owned()
}

#[tokio::test]
async fn an_app_token_is_its_account_and_nothing_else() {
    let t = setup();
    let admin = first_admin(&t).await;
    let bob = user(&t, &admin, "bob", "user").await;
    let token = app_token(&t, &bob).await;
    let bob_is = whoami(&t, &bob).await;
    let r = with_token(&t, Method::GET, "/whoami", &token).send().await;
    assert_eq!(r.body, bob_is);
    // The token decides, even beside someone else's cookie, and a bad one
    // never falls back to it.
    let r = with_token(&t, Method::GET, "/whoami", &token)
        .cookie(&admin)
        .send()
        .await;
    assert_eq!(r.body, bob_is);
    let r = with_token(&t, Method::GET, "/whoami", "wrong")
        .cookie(&admin)
        .send()
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert!(r.json["error"].is_string(), "{}", r.body);

    // Not a session, not even an admin's: it can't make tokens or accounts.
    let root = app_token(&t, &admin).await;
    let r = with_token(&t, Method::POST, "/account/tokens", &root)
        .cookie(&admin)
        .fields(&[("label", "x"), ("days", "0")])
        .send()
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let r = with_token(&t, Method::GET, "/admin/users", &root)
        .send()
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn app_tokens_end_when_revoked_or_with_every_session() {
    let t = setup();
    let admin = first_admin(&t).await;
    let works = async |token: &str| {
        with_token(&t, Method::GET, "/whoami", token)
            .send()
            .await
            .status
            == StatusCode::OK
    };

    // One, by its button on the account page.
    let (a, b) = (app_token(&t, &admin).await, app_token(&t, &admin).await);
    let page = req(&t, Method::GET, "/account").cookie(&admin).send().await;
    assert!(page.body.contains("Phone") && !page.body.contains(&a));
    let start =
        page.body.find("name=\"token\" value=\"").unwrap() + "name=\"token\" value=\"".len();
    let id = &page.body[start..start + page.body[start..].find('"').unwrap()];
    req(&t, Method::POST, "/account/tokens/revoke")
        .cookie(&admin)
        .fields(&[("token", id)])
        .send()
        .await;
    assert!(!works(&a).await && works(&b).await);

    // All, with a password change, a used setup link, logging out
    // everywhere, or the account.
    let resp = req(&t, Method::POST, "/account/password")
        .cookie(&admin)
        .fields(&[("current", PW), ("password", PW), ("confirm", PW)])
        .send()
        .await;
    let admin = session_cookie(&resp).unwrap();
    assert!(!works(&b).await);

    let bob = user(&t, &admin, "bob", "user").await;
    let c = app_token(&t, &bob).await;
    let id = t.auth.users().by_name("bob").unwrap().id;
    let reset = req(&t, Method::POST, &format!("/admin/users/{id}/reset"))
        .cookie(&admin)
        .send()
        .await;
    assert!(works(&c).await, "the link isn't used yet");
    let start = reset.body.find("/setup/").unwrap();
    let link = &reset.body[start..start + reset.body[start..].find('"').unwrap()];
    let resp = req(&t, Method::POST, link)
        .fields(&[("password", PW), ("confirm", PW)])
        .send()
        .await;
    let bob = session_cookie(&resp).unwrap();
    assert!(!works(&c).await);

    let d = app_token(&t, &bob).await;
    req(&t, Method::POST, "/account/sessions/end-all")
        .cookie(&bob)
        .send()
        .await;
    assert!(!works(&d).await);

    let (_, bob, _) = login(&t, "bob", PW).await;
    let e = app_token(&t, &bob.unwrap()).await;
    assert!(works(&e).await);
    req(&t, Method::POST, &format!("/admin/users/{id}/remove"))
        .cookie(&admin)
        .send()
        .await;
    assert!(!works(&e).await);
}

#[tokio::test]
async fn a_web_app_on_another_origin_can_write_with_a_token_only() {
    let t = setup();
    let admin = first_admin(&t).await;
    let token = app_token(&t, &admin).await;
    let cross = |r: Req| {
        r.header(header::ORIGIN, "https://app.example")
            .header("sec-fetch-site", "cross-site")
    };
    // `/logout` answers anyone it lets through.
    let r = cross(with_token(&t, Method::POST, "/logout", &token));
    assert_eq!(r.send().await.status, StatusCode::SEE_OTHER);
    let r = cross(req(&t, Method::POST, "/logout").cookie(&admin));
    assert_eq!(r.send().await.status, StatusCode::FORBIDDEN);
    let r = cross(with_token(&t, Method::POST, "/logout", "wrong").cookie(&admin));
    assert_eq!(r.send().await.status, StatusCode::UNAUTHORIZED);
}
