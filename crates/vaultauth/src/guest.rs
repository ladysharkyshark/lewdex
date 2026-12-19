//! Guest passes on the web: `/pass/{id}/{secret}` turns a pass link into a
//! cookie, and `/admin/passes` is where admins make and revoke passes.
//!
//! The guest cookie holds the pass's ID and secret, so it keeps working
//! across restarts (sessions don't yet, #50) and no per-guest state is kept.
//! It is checked against the store on every request ([`crate::Auth`]'s
//! `identify`), so revoking a pass ends it for every browser at once.

use std::time::Duration;

use axum::{
    Form, Router,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use tower_sessions::cookie::{Cookie, SameSite};

use crate::{
    Auth, GUEST_COOKIE, Pass, pages,
    routes::{Session, blocking, same_origin},
};

pub(crate) fn router(auth: Auth) -> Router {
    Router::new()
        .route("/pass/{id}/{secret}", get(redeem))
        .route("/admin/passes", get(admin_page).post(admin_create))
        .route("/admin/passes/{id}/revoke", post(admin_revoke))
        .with_state(auth)
}

/// The pass ID and secret in the request's guest cookie, if it has one
/// that is well formed.
pub(crate) fn presented(headers: &HeaderMap) -> Option<(String, String)> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| Cookie::split_parse(v.to_owned()))
        .filter_map(Result::ok)
        .find(|c| c.name() == GUEST_COOKIE)
        .and_then(|c| {
            let (id, secret) = c.value().split_once('.')?;
            Some((id.to_owned(), secret.to_owned()))
        })
}

impl Auth {
    fn guest_cookie(&self, value: String) -> Cookie<'static> {
        Cookie::build((GUEST_COOKIE, value))
            .http_only(true)
            .same_site(SameSite::Lax)
            .secure(self.inner.config.secure_cookie)
            .path("/")
            .build()
    }

    /// `Set-Cookie` for `pass`: lasts exactly as long as the pass.
    fn guest_cookie_for(&self, pass: &Pass, secret: &str) -> HeaderValue {
        let mut cookie = self.guest_cookie(format!("{}.{secret}", pass.id));
        let left = pass
            .expires
            .saturating_sub(vaultclock::unix_secs(self.now()));
        cookie.set_max_age(time::Duration::seconds(
            i64::try_from(left).unwrap_or(i64::MAX),
        ));
        HeaderValue::from_str(&cookie.to_string()).expect("a cookie is a valid header value")
    }

    /// `Set-Cookie` that deletes the guest cookie.
    pub(crate) fn guest_cookie_removal(&self) -> HeaderValue {
        let mut cookie = self.guest_cookie(String::new());
        cookie.make_removal();
        HeaderValue::from_str(&cookie.to_string()).expect("a cookie is a valid header value")
    }
}

/// A response the secret in its URL must not leak from: not stored, and no
/// `Referer` from wherever it leads.
fn sealed(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

async fn redeem(
    State(auth): State<Auth>,
    session: Session,
    Path((id, secret)): Path<(String, String)>,
) -> Response {
    // Someone logged in already sees more than a guest: leave them be.
    if session.user().await.is_some() {
        return sealed(Redirect::to("/").into_response());
    }
    match auth.passes().check(&id, &secret) {
        Some(pass) => {
            tracing::info!(pass = %pass.id, "guest pass opened");
            let mut resp = Redirect::to("/").into_response();
            resp.headers_mut()
                .append(header::SET_COOKIE, auth.guest_cookie_for(&pass, &secret));
            sealed(resp)
        }
        None => {
            tracing::debug!("refused an unknown, revoked or expired guest pass");
            sealed(auth.page(
                StatusCode::NOT_FOUND,
                "Guest pass",
                pages::message(
                    "This guest pass doesn't work",
                    "It has expired, was revoked, or the link is incomplete. Ask whoever sent it for a new one.",
                ),
            ))
        }
    }
}

impl Auth {
    fn passes_view(
        &self,
        error: Option<&str>,
        issued: Option<(&Pass, &str)>,
        status: StatusCode,
    ) -> Response {
        let passes = self.passes().live();
        self.page(
            status,
            "Guest passes",
            pages::admin_passes(
                &passes,
                self.inner.config.guest_pass,
                vaultclock::unix_secs(self.now()),
                error,
                issued,
            ),
        )
    }
}

async fn admin_page(State(auth): State<Auth>, session: Session) -> Response {
    match auth.admin(&session).await {
        Ok(_) => auth.passes_view(None, None, StatusCode::OK),
        Err(resp) => resp,
    }
}

#[derive(Deserialize)]
struct CreateForm {
    label: String,
    amount: String,
    unit: String,
}

/// The lifetime a form asks for: a whole number of hours or days.
fn lifetime(amount: &str, unit: &str) -> Option<Duration> {
    let n: u64 = amount.trim().parse().ok()?;
    let scale = match unit {
        "hours" => 3600,
        "days" => 86_400,
        _ => return None,
    };
    n.checked_mul(scale).map(Duration::from_secs)
}

async fn admin_create(
    State(auth): State<Auth>,
    session: Session,
    headers: HeaderMap,
    Form(form): Form<CreateForm>,
) -> Response {
    if let Err(resp) = auth.admin(&session).await {
        return resp;
    }
    if !same_origin(&headers) {
        return auth.cross_site();
    }
    let Some(wanted) = lifetime(&form.amount, &form.unit) else {
        return auth.passes_view(
            Some("The lifetime must be a whole number of hours or days."),
            None,
            StatusCode::BAD_REQUEST,
        );
    };
    let lifetime = auth.inner.config.guest_pass.clamp(wanted);
    let passes = auth.passes().clone();
    let label = form.label;
    match blocking(move || passes.issue(&label, lifetime)).await {
        Ok(issued) => {
            tracing::info!(pass = %issued.pass.id, lifetime_s = lifetime.as_secs(), "guest pass created");
            auth.passes_view(None, Some((&issued.pass, &issued.link())), StatusCode::OK)
        }
        Err(_) => auth.passes_view(
            Some("The pass couldn't be saved."),
            None,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

async fn admin_revoke(
    State(auth): State<Auth>,
    session: Session,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = auth.admin(&session).await {
        return resp;
    }
    if !same_origin(&headers) {
        return auth.cross_site();
    }
    let passes = auth.passes().clone();
    let target = id.clone();
    match blocking(move || passes.revoke(&target)).await {
        Ok(true) => {
            tracing::info!(pass = %id, "guest pass revoked");
            Redirect::to("/admin/passes").into_response()
        }
        Ok(false) => auth.not_found(),
        Err(_) => auth.passes_view(
            Some("The change couldn't be saved."),
            None,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifetimes_from_the_form() {
        let h = |n: u64| Some(Duration::from_secs(n * 3600));
        assert_eq!(lifetime("14", "days"), h(14 * 24));
        assert_eq!(lifetime(" 3 ", "hours"), h(3));
        for (a, u) in [
            ("", "days"),
            ("1.5", "days"),
            ("-1", "hours"),
            ("1", "weeks"),
        ] {
            assert_eq!(lifetime(a, u), None, "{a} {u}");
        }
        assert_eq!(lifetime("99999999999999999999", "days"), None);
    }

    #[test]
    fn the_guest_cookie_is_found_among_others() {
        let mut h = HeaderMap::new();
        h.append(
            header::COOKIE,
            HeaderValue::from_static("a=1; pornvault_guest=ID.SECRET"),
        );
        assert_eq!(presented(&h), Some(("ID".into(), "SECRET".into())));
        let mut h = HeaderMap::new();
        h.append(header::COOKIE, HeaderValue::from_static("a=1"));
        h.append(
            header::COOKIE,
            HeaderValue::from_static("pornvault_guest=X.Y"),
        );
        assert_eq!(presented(&h), Some(("X".into(), "Y".into())));
        let mut h = HeaderMap::new();
        h.append(
            header::COOKIE,
            HeaderValue::from_static("pornvault_guest=nodot"),
        );
        assert_eq!(presented(&h), None);
        assert_eq!(presented(&HeaderMap::new()), None);
    }
}

#[cfg(test)]
mod http_tests {
    //! The pass flow through the real layers: an admin makes a pass, a
    //! stranger opens its link, becomes a guest, and stops being one when
    //! the pass is revoked or expires.

    use std::sync::Arc;

    use axum::{
        Router,
        http::{StatusCode, header},
        routing::get,
    };
    use statedir::StateDir;
    use vaulttest::{Req, Resp};

    use crate::{
        Auth, Config, GUEST_COOKIE, Identity,
        users::tests::{ManualClock, clock},
    };

    struct T {
        _tmp: tempfile::TempDir,
        auth: Auth,
        app: Router,
        t: Arc<ManualClock>,
    }

    const PASSWORD: &str = "correct horse";

    fn setup() -> T {
        let tmp = tempfile::tempdir().unwrap();
        let state = StateDir::open(tmp.path()).unwrap();
        let (now, t) = clock();
        let config = Config {
            secure_cookie: false,
            clock: now,
            ..Config::default()
        };
        let auth = Auth::open(&state, config, Arc::new(|_, body| body)).unwrap();
        auth.users()
            .create_first_admin("admin", password_auth::generate_hash(PASSWORD))
            .unwrap();
        // What the app sees: the identity, as text.
        let inner = Router::new().route(
            "/whoami",
            get(|id: Identity| async move {
                match id {
                    Identity::Stranger => "stranger".to_owned(),
                    Identity::Guest { pass } => format!("guest {pass}"),
                    Identity::User { admin, .. } => format!("user admin={admin}"),
                }
            }),
        );
        let app = auth.apply(inner);
        T {
            _tmp: tmp,
            auth,
            app,
            t,
        }
    }

    impl T {
        fn get(&self, uri: &str, cookie: Option<&str>) -> Req {
            let req = Req::get(self.app.clone(), uri).header(header::HOST, "vault.example");
            match cookie {
                Some(c) => req.cookie(c),
                None => req,
            }
        }

        fn post(&self, uri: &str, cookie: Option<&str>, form: &str) -> Req {
            let req = Req::post(self.app.clone(), uri)
                .header(header::HOST, "vault.example")
                .form(form);
            match cookie {
                Some(c) => req.cookie(c),
                None => req,
            }
        }
    }

    async fn admin_cookie(t: &T) -> String {
        let r = t
            .post(
                "/login",
                None,
                &format!("username=admin&password={}", PASSWORD.replace(' ', "+")),
            )
            .send()
            .await;
        let status = r.status;
        assert_eq!(status, StatusCode::SEE_OTHER);
        r.cookie(crate::COOKIE).expect("a session cookie")
    }

    /// Makes a pass through the admin page and returns its link.
    async fn make_pass(t: &T, admin: &str, form: &str) -> String {
        let Resp { status, body, .. } = t.post("/admin/passes", Some(admin), form).send().await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let start = body.find("href=\"/pass/").expect("the link is shown") + 6;
        let end = start + body[start..].find('"').unwrap();
        body[start..end].to_owned()
    }

    async fn whoami(t: &T, cookie: Option<&str>) -> String {
        t.get("/whoami", cookie).send().await.body
    }

    #[tokio::test]
    async fn a_pass_link_makes_a_guest_until_it_is_revoked() {
        let t = setup();
        let admin = admin_cookie(&t).await;
        let link = make_pass(&t, &admin, "label=Sam&amount=14&unit=days").await;
        let pass = t.auth.passes().live().pop().unwrap();
        assert_eq!(pass.label, "Sam");
        assert_eq!(pass.expires - pass.created, 14 * 86_400);

        let r = t.get(&link, None).send().await;
        let status = r.status;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(
            r.headers[header::LOCATION],
            "/",
            "the secret leaves the address bar"
        );
        assert_eq!(r.headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(r.headers[header::REFERRER_POLICY], "no-referrer");
        let set = r.set_cookie(GUEST_COOKIE).expect("a guest cookie");
        assert!(set.contains("HttpOnly"), "{set}");
        assert!(set.contains("SameSite=Lax"), "{set}");
        assert!(set.contains("Path=/"), "{set}");
        assert!(set.contains(&format!("Max-Age={}", 14 * 86_400)), "{set}");
        let guest = r.cookie(GUEST_COOKIE).unwrap();
        assert_eq!(whoami(&t, Some(&guest)).await, format!("guest {}", pass.id));

        // Revoking ends it at once, and the stale cookie is cleared.
        let Resp { status, .. } = t
            .post(
                &format!("/admin/passes/{}/revoke", pass.id),
                Some(&admin),
                "",
            )
            .send()
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let r = t.get("/whoami", Some(&guest)).send().await;
        let body = &r.body;
        assert_eq!(body, "stranger");
        let cleared = r.set_cookie(GUEST_COOKIE).expect("the cookie is removed");
        assert!(cleared.contains("Max-Age=0"), "{cleared}");
        // And the link no longer works.
        let r = t.get(&link, None).send().await;
        let status = r.status;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(r.set_cookie(GUEST_COOKIE).is_none());
    }

    #[tokio::test]
    async fn a_pass_ends_when_it_expires() {
        let t = setup();
        let admin = admin_cookie(&t).await;
        let link = make_pass(&t, &admin, "label=&amount=2&unit=hours").await;
        let r = t.get(&link, None).send().await;
        let guest = r.cookie(GUEST_COOKIE).unwrap();
        t.t.advance(std::time::Duration::from_secs(7199));
        assert!(whoami(&t, Some(&guest)).await.starts_with("guest "));
        t.t.advance(std::time::Duration::from_secs(1));
        assert_eq!(whoami(&t, Some(&guest)).await, "stranger");
        assert_eq!(
            t.get(&link, None).send().await.status,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn lifetimes_are_clamped_to_the_bounds() {
        let t = setup();
        let admin = admin_cookie(&t).await;
        make_pass(&t, &admin, "label=long&amount=1000&unit=days").await;
        make_pass(&t, &admin, "label=short&amount=0&unit=hours").await;
        let live = t.auth.passes().live();
        let life = |label: &str| {
            let p = live.iter().find(|p| p.label == label).unwrap();
            p.expires - p.created
        };
        assert_eq!(life("long"), 90 * 86_400);
        assert_eq!(life("short"), 3600);
        let Resp { status, body, .. } = t
            .post(
                "/admin/passes",
                Some(&admin),
                "label=x&amount=1.5&unit=days",
            )
            .send()
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("whole number"), "{body}");
    }

    #[tokio::test]
    async fn forged_or_tampered_guest_cookies_are_strangers() {
        let t = setup();
        let admin = admin_cookie(&t).await;
        let link = make_pass(&t, &admin, "label=a&amount=1&unit=days").await;
        let r = t.get(&link, None).send().await;
        let guest = r.cookie(GUEST_COOKIE).unwrap();
        let (id, secret) = guest
            .strip_prefix(&format!("{GUEST_COOKIE}="))
            .unwrap()
            .split_once('.')
            .unwrap();
        for bad in [
            format!("{GUEST_COOKIE}={id}.x{secret}"),
            format!("{GUEST_COOKIE}={id}."),
            format!("{GUEST_COOKIE}=.{secret}"),
            format!("{GUEST_COOKIE}={id}"),
            format!("{GUEST_COOKIE}=AAAAAAAAAAAAAAAAAAAAAA.{secret}"),
        ] {
            assert_eq!(whoami(&t, Some(&bad)).await, "stranger", "{bad}");
        }
        // A wrong secret in the link sets nothing.
        let wrong = format!("/pass/{id}/{}", "A".repeat(43));
        let r = t.get(&wrong, None).send().await;
        let status = r.status;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(r.set_cookie(GUEST_COOKIE).is_none());
    }

    #[tokio::test]
    async fn a_logged_in_user_outranks_a_guest_cookie() {
        let t = setup();
        let admin = admin_cookie(&t).await;
        let link = make_pass(&t, &admin, "label=a&amount=1&unit=days").await;
        // Opening a pass while logged in changes nothing.
        let r = t.get(&link, Some(&admin)).send().await;
        let status = r.status;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert!(r.set_cookie(GUEST_COOKIE).is_none());
        let r = t.get(&link, None).send().await;
        let guest = r.cookie(GUEST_COOKIE).unwrap();
        let both = format!("{admin}; {guest}");
        assert_eq!(whoami(&t, Some(&both)).await, "user admin=true");
    }

    #[tokio::test]
    async fn only_admins_reach_the_pass_admin_page() {
        let t = setup();
        let admin = admin_cookie(&t).await;
        let link = make_pass(&t, &admin, "label=a&amount=1&unit=days").await;
        let r = t.get(&link, None).send().await;
        let guest = r.cookie(GUEST_COOKIE).unwrap();
        let id = t.auth.passes().live()[0].id.clone();
        for who in [None, Some(guest.as_str())] {
            assert_eq!(
                t.get("/admin/passes", who).send().await.status,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                t.post("/admin/passes", who, "label=x&amount=1&unit=days")
                    .send()
                    .await
                    .status,
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                t.post(&format!("/admin/passes/{id}/revoke"), who, "")
                    .send()
                    .await
                    .status,
                StatusCode::NOT_FOUND
            );
        }
        assert_eq!(t.auth.passes().live().len(), 1, "nothing changed");
        let Resp { status, body, .. } = t.get("/admin/passes", Some(&admin)).send().await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Revoke"), "{body}");
        assert!(!body.contains("/pass/"), "the secret is never shown again");
    }

    #[tokio::test]
    async fn pass_forms_from_another_site_are_refused() {
        let t = setup();
        let admin = admin_cookie(&t).await;
        let r = t
            .post("/admin/passes", Some(&admin), "label=x&amount=1&unit=days")
            .header(header::ORIGIN, "https://evil.example")
            .send()
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert!(t.auth.passes().live().is_empty());
        make_pass(&t, &admin, "label=a&amount=1&unit=days").await;
        let id = t.auth.passes().live()[0].id.clone();
        let r = t
            .post(&format!("/admin/passes/{id}/revoke"), Some(&admin), "")
            .header("sec-fetch-site", "cross-site")
            .send()
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert_eq!(t.auth.passes().live().len(), 1);
        assert_eq!(
            t.post("/admin/passes/nope/revoke", Some(&admin), "")
                .send()
                .await
                .status,
            StatusCode::NOT_FOUND
        );
    }
}
