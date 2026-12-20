//! What the sections are: the top-level folders of the media root that hold
//! a [`FILE`], which gives each one its [`Type`], display name and icon.
//! Read once at startup ([`Defs::read`], [`install`]); a folder without a usable file is
//! logged as an error and left out of the library.
//!
//! ```toml
//! type = "pro"      # or "amateur"
//! name = "Studios"
//! icon = "movie"    # a Material Symbols name
//! ```

use std::{
    path::Path,
    sync::{Arc, OnceLock},
};

use serde::Deserialize;

/// The file in a section's folder that defines it.
pub const FILE: &str = "section.toml";

/// Material Symbols icon names, one per line, sorted bytewise (`LC_ALL=C
/// sort -u`) so [`known_icon`] can binary-search it. Generated from
/// `https://fonts.google.com/metadata/icons`; see the README.
const ICONS: &str = include_str!("material-symbols.txt");

/// How a section's folders are read (see [`crate::meta::derived`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Type {
    /// `<Studio>/<Sub-studio>/…/<file>`: studios nest to any depth.
    Pro,
    /// `<Person>/<Collection>/…/<file>`: one folder per person.
    Amateur,
}

/// One section, as its [`FILE`] defines it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    /// The folder's name: the URL segment and the key in `sections.json`.
    #[serde(skip)]
    pub dir: String,
    #[serde(rename = "type")]
    pub kind: Type,
    /// Shown in the menu bar, crumbs and page titles.
    pub name: String,
    /// A Material Symbols icon name.
    pub icon: String,
}

/// Every section, sorted by folder name.
#[derive(Debug, Default)]
pub struct Defs(Vec<Section>);

impl Defs {
    /// Reads the top-level folders of `root`. Only failing to list `root`
    /// is an error; a folder without a usable [`FILE`] is logged and
    /// skipped. Blocking.
    pub fn read(root: &Path) -> std::io::Result<Defs> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(root)? {
            let entry = entry?;
            let path = entry.path();
            let Ok(dir) = entry.file_name().into_string() else {
                tracing::error!(path = %path.display(), "folder name is not UTF-8; not a section");
                continue;
            };
            if !crate::library::safe_segment(&dir) || !path.is_dir() {
                continue;
            }
            let file = path.join(FILE);
            let parsed = std::fs::read_to_string(&file)
                .map_err(|e| e.to_string())
                .and_then(|text| parse(&text));
            match parsed {
                Ok(section) => out.push(Section { dir, ..section }),
                Err(error) => {
                    tracing::error!(path = %file.display(), %error, "no usable section file; folder ignored");
                }
            }
        }
        out.sort_by(|a, b| a.dir.cmp(&b.dir));
        Ok(Defs(out))
    }

    /// The section in folder `dir`.
    pub fn get(&self, dir: &str) -> Option<&Section> {
        self.0
            .binary_search_by(|s| s.dir.as_str().cmp(dir))
            .ok()
            .map(|i| &self.0[i])
    }

    /// The section a library path is in.
    pub fn of(&self, rel: &str) -> Option<&Section> {
        self.get(super::section_of(rel)?)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Section> {
        self.0.iter()
    }
}

/// A [`FILE`]'s contents, `dir` left empty.
fn parse(text: &str) -> Result<Section, String> {
    let s: Section = toml::from_str(text).map_err(|e| e.to_string())?;
    if s.name.trim().is_empty() {
        return Err("name is empty".into());
    }
    if !known_icon(&s.icon) {
        return Err(format!("{:?} is not a Material Symbols icon name", s.icon));
    }
    Ok(s)
}

fn known_icon(name: &str) -> bool {
    ICONS
        .lines()
        .collect::<Vec<_>>()
        .binary_search(&name)
        .is_ok()
}

static DEFS: OnceLock<Arc<Defs>> = OnceLock::new();

/// Makes `defs` the sections for the rest of the run. Once, at startup,
/// before anything reads [`defs`]; a second call is ignored.
pub fn install(defs: Defs) {
    // Tests share one process and its fixed sections (see `defs`).
    if cfg!(test) {
        return;
    }
    if DEFS.set(Arc::new(defs)).is_err() {
        tracing::warn!("sections already installed; kept the first");
    }
}

/// The sections, as read at startup. Empty until [`install`]; in tests,
/// `pro` and `amateur` of their own types.
pub fn defs() -> &'static Defs {
    #[cfg(test)]
    DEFS.get_or_init(|| {
        let section = |dir: &str, kind, name: &str, icon: &str| Section {
            dir: dir.into(),
            kind,
            name: name.into(),
            icon: icon.into(),
        };
        Arc::new(Defs(vec![
            section(
                crate::library::AMATEUR,
                Type::Amateur,
                "Amateur",
                "photo_camera",
            ),
            section(crate::library::PRO, Type::Pro, "Pro", "movie"),
        ]))
    });
    static EMPTY: Defs = Defs(Vec::new());
    DEFS.get().map_or(&EMPTY, |d| d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_list_is_sorted_bytewise_without_repeats() {
        let names: Vec<&str> = ICONS.lines().collect();
        assert!(names.len() > 1000);
        assert!(
            names.windows(2).all(|w| w[0] < w[1]),
            "regenerate with LC_ALL=C sort -u"
        );
        assert!(known_icon("movie") && known_icon("zoom_out_map") && known_icon("10k"));
        assert!(!known_icon("Movie") && !known_icon("") && !known_icon("not_an_icon"));
    }

    #[test]
    fn every_icon_the_code_uses_is_listed() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    // Calls of `beer::icon` with a literal name.
                    for (at, _) in text.match_indices("icon(\"") {
                        if text[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_') {
                            continue;
                        }
                        let name = text[at + 6..].split('"').next().unwrap();
                        assert!(known_icon(name), "{name} in {}", path.display());
                    }
                }
            }
        }
    }

    #[test]
    fn a_section_file_parses() {
        let s = parse("type = \"amateur\"\nname = \"People\"\nicon = \"photo_camera\"\n").unwrap();
        assert_eq!(
            (s.kind, s.name.as_str(), s.icon.as_str()),
            (Type::Amateur, "People", "photo_camera")
        );
        for bad in [
            "name = \"X\"\nicon = \"movie\"",
            "type = \"Pro\"\nname = \"X\"\nicon = \"movie\"",
            "type = \"pro\"\nname = \" \"\nicon = \"movie\"",
            "type = \"pro\"\nname = \"X\"\nicon = \"no_such_icon\"",
            "type = \"pro\"\nname = \"X\"\nicon = \"movie\"\ncolour = \"red\"",
            "type = \"pro\"\nname = \"X\"",
            "not toml",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn folders_without_a_usable_file_are_left_out() {
        let tmp = crate::testutil::scratch();
        let root = tmp.path();
        for dir in ["films", "home", "broken", "bare", ".hidden"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("films").join(FILE),
            "type = \"pro\"\nname = \"Films\"\nicon = \"movie\"",
        )
        .unwrap();
        std::fs::write(
            root.join("home").join(FILE),
            "type = \"amateur\"\nname = \"Home\"\nicon = \"home\"",
        )
        .unwrap();
        std::fs::write(root.join("broken").join(FILE), "type = \"pro\"").unwrap();
        std::fs::write(
            root.join(".hidden").join(FILE),
            "type = \"pro\"\nname = \"H\"\nicon = \"movie\"",
        )
        .unwrap();
        std::fs::write(root.join("loose.mp4"), b"x").unwrap();
        let defs = Defs::read(root).unwrap();
        let dirs: Vec<&str> = defs.iter().map(|s| s.dir.as_str()).collect();
        assert_eq!(dirs, ["films", "home"]);
        assert_eq!(defs.of("home/Ann/a.jpg").unwrap().kind, Type::Amateur);
        assert_eq!(defs.get("films").unwrap().name, "Films");
        assert!(defs.get("bare").is_none() && defs.of("broken/x").is_none());
    }
}
