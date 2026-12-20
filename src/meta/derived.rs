//! Attributes that come from where a file sits, not from what it says.
//! What a folder means depends on its section's type:
//!
//! ```text
//! <pro section>/<Studio>/<Sub-studio>/…/<file>   studios: [Studio, Sub-studio, …]
//! <amateur section>/<Person>/<Coll>/…/<file>     performer: Person, collections: [Coll, …]
//! ```
//!
//! Studios and collections come only from folders, never from embedded
//! metadata, so there is one source of truth. Nothing here is ever written
//! to a file or to the metadata store: it is worked out from the path
//! whenever it is needed, which is cheap.

use crate::sections::defs::{self, Type};

use super::model::Metadata;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathAttrs<'a> {
    /// The section's folder, when the path is in a defined section.
    pub section: &'a str,
    /// The chain of studios, outermost first (pro sections only).
    pub studios: Vec<&'a str>,
    /// The person an amateur section's folder is for.
    pub performer: Option<&'a str>,
    /// The chain of collections under that person, outermost first.
    pub collections: Vec<&'a str>,
}

impl<'a> PathAttrs<'a> {
    /// `rel` is a file's path relative to the media root.
    pub fn of(rel: &'a str) -> PathAttrs<'a> {
        let mut parts = rel.trim_matches('/').split('/');
        let Some(section) = parts.next() else {
            return PathAttrs::default();
        };
        let mut folders: Vec<&str> = parts.collect();
        folders.pop(); // the file name
        match defs::defs().get(section).map(|s| s.kind) {
            Some(Type::Pro) => PathAttrs {
                section,
                studios: folders,
                ..PathAttrs::default()
            },
            Some(Type::Amateur) if !folders.is_empty() => PathAttrs {
                section,
                performer: Some(folders.remove(0)),
                collections: folders,
                ..PathAttrs::default()
            },
            Some(Type::Amateur) => PathAttrs {
                section,
                ..PathAttrs::default()
            },
            None => PathAttrs::default(),
        }
    }

    /// The folder (relative path) that the `i`th studio stands for.
    pub fn studio_rel(&self, i: usize) -> Option<String> {
        Some(chain_rel(self.section, self.studios.get(..=i)?))
    }

    /// The folder (relative path) that the `i`th collection stands for.
    pub fn collection_rel(&self, i: usize) -> Option<String> {
        let mut chain: Vec<&str> = self.performer.into_iter().collect();
        chain.extend(self.collections.get(..=i)?);
        Some(chain_rel(self.section, &chain))
    }

    /// Performers to show and index: the folder's person first, then those
    /// the file names, without repeating the folder's person.
    pub fn performers<'m>(&self, metadata: &'m Metadata) -> Vec<&'m str>
    where
        'a: 'm,
    {
        let mut out: Vec<&'m str> = self.performer.into_iter().collect();
        for p in &metadata.performers {
            // Same rule as `Metadata::sanitize` uses to de-duplicate.
            if !out.iter().any(|o| o.to_lowercase() == p.to_lowercase()) {
                out.push(p);
            }
        }
        out
    }
}

fn chain_rel(section: &str, chain: &[&str]) -> String {
    let mut s = String::from(section);
    for c in chain {
        s.push('/');
        s.push_str(c);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pro_paths_give_the_studio_chain() {
        let a = PathAttrs::of("pro/Big Studio/Sub/Line/clip.mp4");
        assert_eq!(a.studios, ["Big Studio", "Sub", "Line"]);
        assert_eq!((a.performer, a.collections.len()), (None, 0));
        assert_eq!(a.studio_rel(0).as_deref(), Some("pro/Big Studio"));
        assert_eq!(a.studio_rel(2).as_deref(), Some("pro/Big Studio/Sub/Line"));
        assert_eq!(a.studio_rel(3), None);
        let loose = PathAttrs::of("pro/loose.mp4");
        assert!(loose.studios.is_empty());
        assert_eq!(loose.studio_rel(0), None);
    }

    #[test]
    fn amateur_paths_give_the_person_and_collections() {
        let a = PathAttrs::of("amateur/Jane Doe/Beach/Day 2/p.jpg");
        assert_eq!(a.performer, Some("Jane Doe"));
        assert_eq!(a.collections, ["Beach", "Day 2"]);
        assert!(a.studios.is_empty());
        assert_eq!(
            a.collection_rel(1).as_deref(),
            Some("amateur/Jane Doe/Beach/Day 2")
        );
        assert_eq!(a.collection_rel(2), None);

        let b = PathAttrs::of("amateur/Jane Doe/p.jpg");
        assert_eq!((b.performer, b.collections.len()), (Some("Jane Doe"), 0));
        let loose = PathAttrs::of("amateur/p.jpg");
        assert_eq!((loose.performer, loose.collections.len()), (None, 0));
        assert_eq!(PathAttrs::of("elsewhere/x/p.jpg"), PathAttrs::default());
    }

    #[test]
    fn the_folder_performer_comes_first_and_only_once() {
        let m = Metadata {
            performers: vec!["Ann".into(), "jane doe".into(), "Bo".into()],
            ..Metadata::default()
        };
        let a = PathAttrs::of("amateur/Jane Doe/clip.mp4");
        assert_eq!(a.performers(&m), ["Jane Doe", "Ann", "Bo"]);
        let p = PathAttrs::of("pro/S/clip.mp4");
        assert_eq!(p.performers(&m), ["Ann", "jane doe", "Bo"]);
    }
}
