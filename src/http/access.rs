//! Who may reach what. Authentication lives in the `vaultauth` crate (and
//! so does the CSRF layer, which refuses every cross-site write before any
//! of this runs); this is where its [`Identity`] meets the app.
//!
//! * [`principal`] covers the whole router: it works out once per request
//!   who is asking and which sections they see ([`Principal`]);
//! * every route sits in one group of [`Routes`], and each group has one
//!   gate (a `route_layer`), so a route can't be added without choosing
//!   who may reach it;
//! * a library path in a URL is read through [`LibPath`], which answers 404
//!   for a path whose section the principal may not see.

use std::sync::Arc;

use axum::{
    Router,
    extract::{FromRequestParts, Path, RawQuery, Request, State},
    http::{StatusCode, Uri, header, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
};

use vaultauth::{Identity, MediaLinks, UserId, Users};

use super::reply::{self, AppError};
use crate::{
    library,
    sections::{self, Sections},
    views,
};

/// Who is asking, and what they may see: worked out once per request by
/// [`principal`]. Also an extractor; a request the layer never saw is a
/// stranger's.
#[derive(Clone, Debug, Default)]
pub struct Principal {
    identity: Identity,
    /// The account's username, for the page header.
    name: Option<String>,
    /// The sections this principal may see (every known one, for admins).
    sections: Arc<[String]>,
}

impl Principal {
    pub fn new(identity: Identity, name: Option<String>, sections: &Sections) -> Principal {
        let sections = sections
            .all()
            .into_iter()
            .filter(|(_, v)| v.admits(&identity))
            .map(|(k, _)| k)
            .collect();
        Principal {
            identity,
            name,
            sections,
        }
    }

    /// `identity`, seeing no section (for tests that render a page).
    #[cfg(test)]
    pub fn bare(identity: Identity) -> Principal {
        Principal {
            identity,
            ..Principal::default()
        }
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The account's username, when logged in.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// May this principal see `rel` (a library path) and its metadata?
    /// Decided by the visibility of its section (first segment). Admins see
    /// every defined section; nobody sees a folder that isn't one.
    pub fn can_view(&self, rel: &str) -> bool {
        sections::defs::defs()
            .of(rel)
            .is_some_and(|s| self.identity.is_admin() || self.sections.contains(&s.dir))
    }

    /// The sections this principal may see, or `None` for all of them, to
    /// filter a listing by.
    pub fn visible_sections(&self) -> Option<Vec<String>> {
        (!self.identity.is_admin()).then(|| self.sections.to_vec())
    }

    /// The sections this principal may see, every known one for admins:
    /// what the menu bar links to.
    pub fn sections(&self) -> &[String] {
        &self.sections
    }

    /// May this principal modify metadata? Admins, while editing is on.
    pub fn can_edit(&self, policy: &Policy) -> bool {
        policy.editing && self.identity.is_admin()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Principal {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<Principal>()
            .cloned()
            .unwrap_or_default())
    }
}

/// Deployment-level switches.
#[derive(Clone, Debug)]
pub struct Policy {
    /// Whether metadata edits are accepted at all (by admins).
    pub editing: bool,
}

/// What [`principal`] and the [`media`] gate need.
#[derive(Clone, Debug)]
pub struct Access {
    /// For the name in the page header, and whether a signed link's user
    /// still exists and what they may see.
    pub users: Users,
    pub sections: Arc<Sections>,
    /// Checks signed media links.
    pub links: MediaLinks,
}

impl Access {
    fn principal(&self, identity: Identity) -> Principal {
        let name = identity
            .user_id()
            .and_then(|id| self.users.get(id))
            .map(|a| a.username);
        Principal::new(identity, name, &self.sections)
    }

    /// What the account `id` may see, for someone holding a link it signed;
    /// `None` once the account is gone.
    pub fn as_user(&self, id: UserId) -> Option<Principal> {
        let account = self.users.get(&id)?;
        Some(self.principal(Identity::User {
            admin: account.is_admin(),
            id,
        }))
    }
}

/// For the whole router, inside `vaultauth`'s layers (it reads the
/// [`Identity`] they set): attaches the [`Principal`] to the request and
/// renders every page for it ([`views::VIEWER`]), in the card layout its
/// `layout` cookie asks for ([`views::MASONRY`]).
pub async fn principal(State(access): State<Access>, mut req: Request, next: Next) -> Response {
    let identity = req
        .extensions()
        .get::<Identity>()
        .cloned()
        .unwrap_or_default();
    let who = access.principal(identity);
    req.extensions_mut().insert(who.clone());
    // Set by `set_layout` in main.rs.
    let masonry = req
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .any(|c| c.trim() == "layout=masonry");
    let page = views::MASONRY.scope(masonry, next.run(req));
    views::VIEWER.scope(who, page).await
}

// ---------------------------------------------------------------- groups

/// The router, by who may reach each route. Every route goes in exactly
/// one group; [`Routes::build`] puts each group behind its gate.
#[derive(Default)]
pub struct Routes {
    /// Anyone: the stylesheets and scripts, `robots.txt`, and `vaultauth`'s
    /// pages (login, setup, guest pass links), which decide for themselves.
    pub public: Router,
    /// Guests and users; strangers are sent to log in.
    pub pages: Router,
    /// [`Routes::pages`], or a stranger with a signed link to the file:
    /// the file, its thumbnail and its animated preview.
    pub media: Router,
    /// The JSON API for guests and users; strangers get 401.
    pub api: Router,
    /// Admin pages: 404 for everyone else (strangers are sent to log in).
    pub admin_pages: Router,
    /// Admin API: 404 for everyone else (strangers get 401).
    pub admin_api: Router,
}

impl Routes {
    pub fn merge(self, other: Routes) -> Routes {
        Routes {
            public: self.public.merge(other.public),
            pages: self.pages.merge(other.pages),
            media: self.media.merge(other.media),
            api: self.api.merge(other.api),
            admin_pages: self.admin_pages.merge(other.admin_pages),
            admin_api: self.admin_api.merge(other.admin_api),
        }
    }

    /// One router, each group behind its gate (the outer gate of a pair
    /// runs first). Errors are pages in the page groups and JSON in the
    /// API groups ([`reply::html_errors`]); admin answers are never stored.
    pub fn build(self, access: Access) -> Router {
        // axum refuses a `route_layer` on a router with no routes.
        fn gate(group: Router, layer: impl FnOnce(Router) -> Router) -> Router {
            if group.has_routes() {
                layer(group)
            } else {
                group
            }
        }
        let pages = || middleware::from_fn(pages);
        let api = || middleware::from_fn(api);
        let admin = || middleware::from_fn(admin);
        let html = || middleware::map_response(reply::html_errors);
        self.public
            .merge(gate(self.pages, |r| {
                r.route_layer(pages()).route_layer(html())
            }))
            .merge(gate(self.media, |r| {
                r.route_layer(middleware::from_fn_with_state(access, media))
                    .route_layer(html())
            }))
            .merge(gate(self.api, |r| r.route_layer(api())))
            .merge(gate(self.admin_pages, |r| {
                r.route_layer(admin())
                    .route_layer(pages())
                    .route_layer(html())
                    .route_layer(reply::no_store())
            }))
            .merge(gate(self.admin_api, |r| {
                r.route_layer(admin())
                    .route_layer(api())
                    .route_layer(reply::no_store())
            }))
    }
}

/// Where a stranger is sent to log in, coming back to `uri` afterwards.
fn login_redirect(uri: &Uri) -> Response {
    let back = uri.path_and_query().map_or("/", |p| p.as_str());
    if back == "/" {
        return Redirect::to("/login").into_response();
    }
    let next: String = form_urlencoded::byte_serialize(back.as_bytes()).collect();
    Redirect::to(&format!("/login?next={next}")).into_response()
}

async fn pages(who: Principal, req: Request, next: Next) -> Response {
    if who.identity.is_stranger() {
        return login_redirect(req.uri());
    }
    next.run(req).await
}

async fn api(who: Principal, req: Request, next: Next) -> Response {
    if who.identity.is_stranger() {
        return AppError::new(StatusCode::UNAUTHORIZED, "log in first").into_response();
    }
    next.run(req).await
}

async fn admin(who: Principal, req: Request, next: Next) -> Response {
    if !who.identity.is_admin() {
        return AppError::not_found().into_response();
    }
    next.run(req).await
}

/// A stranger's request carrying a genuine, unexpired signed link to the
/// file at `{*path}` is answered for the link's user, whose visibility
/// [`LibPath`] then checks: a link never shows more than its user could
/// see. The `Identity` extension stays `Stranger`, so anything that limits
/// strangers still does.
async fn media(
    State(access): State<Access>,
    who: Principal,
    Path(rel): Path<String>,
    RawQuery(query): RawQuery,
    mut req: Request,
    next: Next,
) -> Response {
    if who.identity.is_stranger() {
        let minter = query
            .and_then(|q| access.links.verify(&rel, &q))
            .and_then(|user| access.as_user(user));
        let Some(minter) = minter else {
            return login_redirect(req.uri());
        };
        req.extensions_mut().insert(minter);
    }
    next.run(req).await
}

// ---------------------------------------------------------------- paths

/// A library path from the URL: the route's `section` and `path`
/// parameters joined, as the router decoded them, without leading or
/// trailing `/`. Rejected with 404 unless every segment is safe
/// ([`library::safe_segment`]) and the principal may see its section.
#[derive(Clone, Debug)]
pub struct LibPath(pub String);

impl<S: Send + Sync> FromRequestParts<S> for LibPath {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, AppError> {
        let Ok(Path(params)) =
            Path::<Vec<(String, String)>>::from_request_parts(parts, state).await
        else {
            return Err(AppError::not_found());
        };
        let joined: Vec<&str> = params
            .iter()
            .filter(|(k, _)| matches!(k.as_str(), "section" | "path"))
            .map(|(_, v)| v.as_str())
            .collect();
        let rel = joined.join("/");
        let rel = rel.trim_matches('/');
        let who = Principal::from_request_parts(parts, state)
            .await
            .unwrap_or_else(|never| match never {});
        if !rel.split('/').all(library::safe_segment) || !who.can_view(rel) {
            tracing::debug!(path = %rel, "hidden or unsafe library path");
            return Err(AppError::not_found());
        }
        Ok(LibPath(rel.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sections(pro: sections::Visibility) -> (tempfile::TempDir, Arc<Sections>) {
        let tmp = crate::testutil::scratch();
        let dir = statedir::StateDir::open(tmp.path()).unwrap();
        let s = Sections::open(dir, sections::Visibility::Users, &["pro", "amateur"]).unwrap();
        s.set("pro", pro).unwrap();
        (tmp, s)
    }

    #[test]
    fn only_admins_edit_and_admins_see_every_section() {
        let (_tmp, s) = sections(sections::Visibility::Admins);
        let on = Policy { editing: true };
        let off = Policy { editing: false };
        let admin = Principal::new(vaultauth::fixtures::admin(), None, &s);
        let user = Principal::new(vaultauth::fixtures::user(1), None, &s);
        let stranger = Principal::new(Identity::Stranger, None, &s);
        assert!(admin.can_edit(&on) && !admin.can_edit(&off));
        assert!(!user.can_edit(&on));
        assert!(admin.can_view("pro/x.mp4") && !admin.can_view("new/x.mp4"));
        assert_eq!(admin.visible_sections(), None);
        assert_eq!(admin.sections(), ["amateur", "pro"]);
        assert!(!user.can_view("pro/x.mp4") && user.can_view("amateur/x.jpg"));
        assert!(!user.can_view("new/x.mp4"), "not a defined section");
        assert_eq!(
            user.visible_sections().as_deref(),
            Some(&["amateur".to_owned()][..])
        );
        assert!(!stranger.can_view("amateur/x.jpg"));
        assert!(!user.can_view("") && !user.can_view("../amateur"));
    }
}
