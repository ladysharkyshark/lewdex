//! Who may see each top-level section of the library (`pro`, `amateur`, and
//! any later ones), stored in `STATE_DIR/sections.json` and set from
//! `/admin/sections`.
//!
//! * `guests`: anyone with a guest pass or an account;
//! * `users`: accounts only;
//! * `admins`: admins only.
//!
//! A section seen for the first time gets `NEW_SECTION_VISIBILITY`
//! (default `admins`) and is written down at once, so a new folder stays
//! private until an admin opens it up, and changing the variable later
//! doesn't flip sections that already have a setting.
//!
//! Anything in a section someone may not see answers 404, never 403: only
//! people with access learn that it exists.

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use axum::{
    Extension, Form, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use maud::{Html, html};
use serde::{Deserialize, Serialize};
use statedir::StateDir;
use vaultauth::Identity;

use crate::{beer, meta::auth::Principal, views};

/// File name in `STATE_DIR`.
pub const FILE: &str = "sections.json";

/// Who may see a section. Ordered from most to least open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Guests,
    Users,
    Admins,
}

impl Visibility {
    pub const ALL: [Visibility; 3] = [Visibility::Guests, Visibility::Users, Visibility::Admins];

    pub fn parse(s: &str) -> Option<Visibility> {
        match s.trim().to_ascii_lowercase().as_str() {
            "guests" => Some(Visibility::Guests),
            "users" => Some(Visibility::Users),
            "admins" => Some(Visibility::Admins),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Visibility::Guests => "guests",
            Visibility::Users => "users",
            Visibility::Admins => "admins",
        }
    }

    /// May `who` see a section with this visibility?
    pub fn admits(self, who: &Identity) -> bool {
        match who {
            Identity::Stranger => false,
            Identity::Guest { .. } => self == Visibility::Guests,
            Identity::User { admin: false, .. } => self <= Visibility::Users,
            Identity::User { admin: true, .. } => true,
        }
    }
}

/// The settings. Reads are in memory; a change is written before it takes
/// effect, and a failed write changes nothing.
#[derive(Debug)]
pub struct Sections {
    map: RwLock<BTreeMap<String, Visibility>>,
    dir: StateDir,
    default: Visibility,
}

impl Sections {
    /// Loads `sections.json` and records `known` sections it doesn't list
    /// yet, with `default`. A file that can't be parsed is an error: falling
    /// back to defaults could open a section up.
    pub fn open(
        dir: StateDir,
        default: Visibility,
        known: &[&str],
    ) -> std::io::Result<Arc<Sections>> {
        let map: BTreeMap<String, Visibility> = match dir.read(FILE)? {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{}/{FILE}: {e}", dir.path().display()),
                )
            })?,
            None => BTreeMap::new(),
        };
        let sections = Sections {
            map: RwLock::new(map),
            dir,
            default,
        };
        let mut added = Vec::new();
        {
            let map = sections.map.read().unwrap_or_else(|e| e.into_inner());
            for name in known {
                if !map.contains_key(*name) {
                    added.push((*name).to_owned());
                }
            }
        }
        if !added.is_empty() {
            let mut next = sections.all().into_iter().collect::<BTreeMap<_, _>>();
            for name in &added {
                next.insert(name.clone(), default);
            }
            sections.save(next)?;
            tracing::info!(sections = ?added, visibility = default.as_str(), "new sections, visible to");
        }
        Ok(Arc::new(sections))
    }

    /// `NEW_SECTION_VISIBILITY` (`guests`, `users` or `admins`; default
    /// `admins`).
    pub fn default_from_env() -> Visibility {
        match std::env::var("NEW_SECTION_VISIBILITY") {
            Ok(v) => Visibility::parse(&v).unwrap_or_else(|| {
                tracing::warn!(value = %v, "ignoring invalid NEW_SECTION_VISIBILITY (guests, users or admins); using admins");
                Visibility::Admins
            }),
            Err(_) => Visibility::Admins,
        }
    }

    fn save(&self, next: BTreeMap<String, Visibility>) -> std::io::Result<()> {
        let mut map = self.map.write().unwrap_or_else(|e| e.into_inner());
        let bytes = serde_json::to_vec_pretty(&next).map_err(std::io::Error::other)?;
        self.dir.write(FILE, &bytes)?;
        *map = next;
        Ok(())
    }

    /// The visibility of `section`; one never seen gets the default.
    pub fn get(&self, section: &str) -> Visibility {
        self.map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(section)
            .copied()
            .unwrap_or(self.default)
    }

    /// Every section with a setting, by name.
    pub fn all(&self) -> Vec<(String, Visibility)> {
        self.map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }

    /// Changes one known section. Blocking (it writes the file).
    pub fn set(&self, section: &str, visibility: Visibility) -> std::io::Result<bool> {
        let mut next: BTreeMap<_, _> = self.all().into_iter().collect();
        match next.get_mut(section) {
            Some(v) => *v = visibility,
            None => return Ok(false),
        }
        self.save(next)?;
        Ok(true)
    }

    /// The sections `who` may see, or `None` for all of them (admins).
    pub fn visible_to(&self, who: &Identity) -> Option<Vec<String>> {
        if who.is_admin() {
            return None;
        }
        Some(
            self.all()
                .into_iter()
                .filter(|(_, v)| v.admits(who))
                .map(|(k, _)| k)
                .collect(),
        )
    }
}

/// The section of a library path: its first segment. `None` for a path
/// that has none or starts with `.`/`..` (never a section).
pub fn section_of(rel: &str) -> Option<&str> {
    let first = rel.split('/').find(|s| !s.is_empty())?;
    (first != "." && first != "..").then_some(first)
}

// ---------------------------------------------------------------- admin page

pub fn router(sections: Arc<Sections>) -> Router {
    Router::new()
        .route("/admin/sections", get(page).post(change))
        .with_state(sections)
}

fn view(sections: &Sections, error: Option<&str>) -> Html {
    views::page(
        "Sections",
        html! {
            section.auth-page {
                div.row.auth-head {
                    h1.max { "Sections" }
                }
                p { "Who may see each top-level folder of the library. Anything hidden answers \"not found\" to everyone else." }
                @if let Some(e) = error {
                    div.auth-alert.error-container role="alert" { (beer::icon("error")) span { (e) } }
                }
                ul.list.border.auth-list {
                    @for (name, v) in sections.all() {
                        li {
                            (beer::icon("folder"))
                            div.max { strong { (name) } }
                            form.auth-actions method="post" action="/admin/sections" {
                                input type="hidden" name="section" value=(name);
                                div.field.border.small {
                                    select name="visibility" aria-label={ "Who may see " (name) } {
                                        @for o in Visibility::ALL {
                                            option value=(o.as_str()) selected[o == v] { (o.as_str()) }
                                        }
                                    }
                                }
                                button.border.small type="submit" { "Save" }
                            }
                        }
                    }
                }
            }
        },
    )
}

fn no_store(mut resp: Response) -> Response {
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    resp
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, views::not_found()).into_response()
}

async fn page(
    State(sections): State<Arc<Sections>>,
    Extension(who): Extension<Principal>,
) -> Response {
    if !who.identity().is_admin() {
        return not_found();
    }
    no_store(view(&sections, None).into_response())
}

#[derive(Deserialize)]
struct ChangeForm {
    section: String,
    visibility: String,
}

async fn change(
    State(sections): State<Arc<Sections>>,
    Extension(who): Extension<Principal>,
    headers: HeaderMap,
    Form(form): Form<ChangeForm>,
) -> Response {
    if !who.identity().is_admin() {
        return not_found();
    }
    if !vaultauth::same_origin(&headers) {
        return (StatusCode::FORBIDDEN, "cross-site request").into_response();
    }
    let Some(visibility) = Visibility::parse(&form.visibility) else {
        return no_store(
            (
                StatusCode::BAD_REQUEST,
                view(&sections, Some("Unknown visibility.")),
            )
                .into_response(),
        );
    };
    let s = Arc::clone(&sections);
    let name = form.section.clone();
    let result = tokio::task::spawn_blocking(move || s.set(&name, visibility))
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)));
    match result {
        Ok(true) => {
            tracing::info!(section = %form.section, visibility = visibility.as_str(), "section visibility changed");
            Redirect::to("/admin/sections").into_response()
        }
        Ok(false) => no_store(
            (
                StatusCode::BAD_REQUEST,
                view(&sections, Some("There is no such section.")),
            )
                .into_response(),
        ),
        Err(error) => {
            tracing::error!(%error, "cannot save section visibility");
            no_store(
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    view(&sections, Some("The change couldn't be saved.")),
                )
                    .into_response(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::member;

    fn guest() -> Identity {
        Identity::Guest {
            pass: vaultauth::PassId::test("p"),
        }
    }

    #[test]
    fn who_sees_what() {
        let (admin, user, guest, stranger) =
            (member(true), member(false), guest(), Identity::Stranger);
        assert!(
            Visibility::Guests.admits(&guest)
                && Visibility::Guests.admits(&user)
                && Visibility::Guests.admits(&admin)
        );
        assert!(
            !Visibility::Users.admits(&guest)
                && Visibility::Users.admits(&user)
                && Visibility::Users.admits(&admin)
        );
        assert!(
            !Visibility::Admins.admits(&guest)
                && !Visibility::Admins.admits(&user)
                && Visibility::Admins.admits(&admin)
        );
        for v in Visibility::ALL {
            assert!(!v.admits(&stranger));
            assert_eq!(Visibility::parse(v.as_str()), Some(v));
        }
        assert_eq!(Visibility::parse("everyone"), None);
    }

    #[test]
    fn sections_of_paths() {
        assert_eq!(section_of("pro/S/a.mp4"), Some("pro"));
        assert_eq!(section_of("/amateur"), Some("amateur"));
        assert_eq!(section_of("//pro/x"), Some("pro"));
        for bad in ["", "/", "../pro", "./pro", "."] {
            assert_eq!(section_of(bad), None, "{bad}");
        }
    }

    #[test]
    fn new_sections_get_the_default_once_and_it_sticks() {
        let tmp = crate::testutil::scratch();
        let dir = StateDir::open(tmp.path()).unwrap();
        let s = Sections::open(dir.clone(), Visibility::Admins, &["pro", "amateur"]).unwrap();
        assert_eq!(s.get("pro"), Visibility::Admins);
        assert!(s.set("pro", Visibility::Guests).unwrap());
        assert!(
            !s.set("nope", Visibility::Guests).unwrap(),
            "unknown sections aren't made up"
        );
        drop(s);
        // A later, more open default doesn't change what is already set.
        let s = Sections::open(dir.clone(), Visibility::Users, &["pro", "amateur", "new"]).unwrap();
        assert_eq!(s.get("pro"), Visibility::Guests);
        assert_eq!(s.get("amateur"), Visibility::Admins);
        assert_eq!(s.get("new"), Visibility::Users);
        assert_eq!(s.visible_to(&member(false)).unwrap(), vec!["new", "pro"]);
        assert_eq!(s.visible_to(&guest()).unwrap(), vec!["pro"]);
        assert_eq!(s.visible_to(&member(true)), None);
    }

    #[test]
    fn a_corrupt_file_is_an_error() {
        let tmp = crate::testutil::scratch();
        let dir = StateDir::open(tmp.path()).unwrap();
        dir.write(FILE, b"{\"pro\":\"everyone\"}").unwrap();
        assert!(Sections::open(dir, Visibility::Admins, &["pro"]).is_err());
    }
}
