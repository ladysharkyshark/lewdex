//! The library's sections: what they are ([`defs`], from each folder's
//! `section.toml`) and who may see each one, stored in
//! `STATE_DIR/sections.json` and set from `/admin/sections`.
//!
//! * `guests`: anyone with a guest pass or an account;
//! * `users`: accounts only;
//! * `admins`: admins only.
//!
//! A section found at startup for the first time gets
//! `NEW_SECTION_VISIBILITY` (default `admins`) and is written down at once,
//! so a new section stays private until an admin opens it up, and changing
//! the variable later doesn't flip sections that already have a setting.
//!
//! Anything in a section someone may not see answers 404, never 403: only
//! people with access learn that it exists.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Form, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use maud::{Html, html};
use serde::{Deserialize, Serialize};
use statedir::{JsonDoc, StateDir};
use strum::VariantArray;
use vaultauth::Identity;

use crate::{
    beer,
    http::{access::Routes, reply::blocking},
    views,
};

pub mod defs;

/// File name in `STATE_DIR`.
pub const FILE: &str = "sections.json";

/// Who may see a section. Ordered from most to least open.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    strum::EnumString,
    strum::IntoStaticStr,
    strum::VariantArray,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase", ascii_case_insensitive)]
pub enum Visibility {
    Guests,
    Users,
    Admins,
}

impl Visibility {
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
    map: JsonDoc<BTreeMap<String, Visibility>>,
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
        let map: JsonDoc<BTreeMap<String, Visibility>> = JsonDoc::open(dir, FILE)?;
        let added: Vec<&str> = {
            let map = map.read();
            known
                .iter()
                .copied()
                .filter(|name| !map.contains_key(*name))
                .collect()
        };
        if !added.is_empty() {
            map.change(|m| {
                for name in &added {
                    m.insert((*name).to_owned(), default);
                }
                Ok::<_, std::io::Error>(())
            })?;
            tracing::info!(sections = ?added, visibility = <&str>::from(default), "new sections, visible to");
        }
        Ok(Arc::new(Sections { map }))
    }

    /// The visibility of `section`, if it has one.
    #[cfg(test)]
    pub fn get(&self, section: &str) -> Option<Visibility> {
        self.map.read().get(section).copied()
    }

    /// Every section (one with a setting but no longer defined is left
    /// out), by folder name.
    pub fn all(&self) -> Vec<(String, Visibility)> {
        self.map
            .read()
            .iter()
            .filter(|(k, _)| defs::defs().get(k).is_some())
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }

    /// Changes one known section. Blocking (it writes the file).
    pub fn set(&self, section: &str, visibility: Visibility) -> std::io::Result<bool> {
        if !self.map.read().contains_key(section) {
            return Ok(false);
        }
        self.map.change(|m| {
            m.insert(section.to_owned(), visibility);
            Ok(true)
        })
    }
}

/// The section of a library path: its first segment. `None` for a path
/// that has none or starts with `.`/`..` (never a section).
pub fn section_of(rel: &str) -> Option<&str> {
    let first = rel.split('/').find(|s| !s.is_empty())?;
    (first != "." && first != "..").then_some(first)
}

// ---------------------------------------------------------------- admin page

pub fn routes(sections: Arc<Sections>) -> Routes {
    Routes {
        admin_pages: Router::new()
            .route("/admin/sections", get(page).post(change))
            .with_state(sections),
        ..Routes::default()
    }
}

fn view(sections: &Sections, error: Option<&str>) -> Html {
    views::page(
        "Sections",
        html! {
            section.auth-page {
                div.row.auth-head {
                    h1.max { "Sections" }
                }
                p { "Who may see each section of the library. Anything hidden answers \"not found\" to everyone else." }
                @if let Some(e) = error {
                    div.auth-alert.error-container role="alert" { (beer::icon("error")) span { (e) } }
                }
                ul.list.border.auth-list {
                    @for (name, v) in sections.all() {
                        @let def = defs::defs().get(&name);
                        li {
                            (beer::icon(def.map_or("folder", |d| d.icon.as_str())))
                            div.max {
                                strong { (def.map_or(name.as_str(), |d| d.name.as_str())) }
                                div { code { (name) "/" } }
                            }
                            form.auth-actions method="post" action="/admin/sections" {
                                input type="hidden" name="section" value=(name);
                                div.field.border.small {
                                    select name="visibility" aria-label={ "Who may see " (name) } {
                                        @for &o in Visibility::VARIANTS {
                                            option value=(<&str>::from(o)) selected[o == v] { (<&str>::from(o)) }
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

async fn page(State(sections): State<Arc<Sections>>) -> Html {
    view(&sections, None)
}

#[derive(Deserialize)]
struct ChangeForm {
    section: String,
    visibility: Visibility,
}

async fn change(State(sections): State<Arc<Sections>>, Form(form): Form<ChangeForm>) -> Response {
    let visibility = form.visibility;
    let s = Arc::clone(&sections);
    let name = form.section.clone();
    match blocking(move || s.set(&name, visibility)).await {
        Ok(Ok(true)) => {
            tracing::info!(section = %form.section, visibility = <&str>::from(visibility), "section visibility changed");
            Redirect::to("/admin/sections").into_response()
        }
        Ok(Ok(false)) => (
            StatusCode::BAD_REQUEST,
            view(&sections, Some("There is no such section.")),
        )
            .into_response(),
        Ok(Err(error)) => {
            tracing::error!(%error, "cannot save section visibility");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                view(&sections, Some("The change couldn't be saved.")),
            )
                .into_response()
        }
        // Logged by the panic hook.
        Err(error) => error.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vaultauth::fixtures::{admin, guest, user};

    #[test]
    fn who_sees_what() {
        let (admin, user, guest, stranger) = (admin(), user(1), guest(), Identity::Stranger);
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
        for &v in Visibility::VARIANTS {
            assert!(!v.admits(&stranger));
            assert_eq!(<&str>::from(v).parse(), Ok(v));
        }
        assert!("everyone".parse::<Visibility>().is_err());
        assert_eq!("Users".parse(), Ok(Visibility::Users));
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
        assert_eq!(s.get("pro"), Some(Visibility::Admins));
        assert!(s.set("pro", Visibility::Guests).unwrap());
        assert!(
            !s.set("nope", Visibility::Guests).unwrap(),
            "unknown sections aren't made up"
        );
        drop(s);
        // A later, more open default doesn't change what is already set.
        let s = Sections::open(dir.clone(), Visibility::Users, &["pro", "amateur", "new"]).unwrap();
        assert_eq!(s.get("pro"), Some(Visibility::Guests));
        assert_eq!(s.get("amateur"), Some(Visibility::Admins));
        assert_eq!(s.get("new"), Some(Visibility::Users));
        let sees = |who| {
            crate::http::access::Principal::new(who, None, &s)
                .sections()
                .to_vec()
        };
        // "new" keeps its setting but isn't a defined section.
        assert_eq!(sees(user(1)), ["pro"]);
        assert_eq!(sees(guest()), ["pro"]);
        assert_eq!(sees(admin()), ["amateur", "pro"]);
    }

    #[test]
    fn a_corrupt_file_is_an_error() {
        let tmp = crate::testutil::scratch();
        let dir = StateDir::open(tmp.path()).unwrap();
        dir.write(FILE, b"{\"pro\":\"everyone\"}").unwrap();
        assert!(Sections::open(dir, Visibility::Admins, &["pro"]).is_err());
    }
}
