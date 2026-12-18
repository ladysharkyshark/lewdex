//! Images that belong to something else instead of being library items:
//!
//! - a folder cover, `cover.<image>` (the Jellyfin/Kodi convention), any case;
//! - a video still, an image with the same file name as a video apart from
//!   the extension (`clip.jpg` next to `clip.mp4`), when
//!   [`ScanRules::video_stills`] is on.
//!
//! The scanner takes them out of a folder's files: they never reach the file
//! table, so nothing that lists, searches or serves library files sees them.
//! The folder or video they belong to keeps a [`Sidecar`] instead.

use std::collections::{HashMap, HashSet};

use crate::{library::Kind, meta::model::Stamp};

use super::{ScannedFile, last_segment};

/// What the scanner treats as a sidecar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanRules {
    /// Same-name images next to videos are the videos' stills, not photos.
    pub video_stills: bool,
}

impl Default for ScanRules {
    fn default() -> Self {
        Self { video_stills: true }
    }
}

/// An image that belongs to a folder or a video, in the same folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sidecar {
    /// File name, without the folder.
    pub name: Box<str>,
    /// mtime and size when the scan saw it.
    pub stamp: Option<Stamp>,
}

/// File name stem of a folder cover.
const COVER_STEM: &str = "cover";

/// When several images fit, the one with the extension that comes first wins.
const PREFERENCE: [&str; 8] = ["jpg", "jpeg", "png", "webp", "avif", "gif", "bmp", ""];

/// Splits `name` into stem and extension at the last dot.
fn split_ext(name: &str) -> (&str, &str) {
    name.rsplit_once('.').unwrap_or((name, ""))
}

fn rank(name: &str) -> usize {
    let ext = split_ext(name).1.to_ascii_lowercase();
    PREFERENCE
        .iter()
        .position(|p| *p == ext)
        .unwrap_or(PREFERENCE.len())
}

/// The preferred of `candidates`, ties broken by name so scans agree.
fn pick(candidates: impl Iterator<Item = ScannedFile>) -> Option<Sidecar> {
    candidates
        .min_by(|a, b| {
            let (a, b) = (last_segment(&a.rel), last_segment(&b.rel));
            (rank(a), a).cmp(&(rank(b), b))
        })
        .map(|f| Sidecar {
            name: last_segment(&f.rel).into(),
            stamp: f.stamp,
        })
}

/// Takes the sidecars out of one folder's `files`: returns the folder's
/// cover and attaches stills to their videos.
pub(super) fn split(files: &mut Vec<ScannedFile>, rules: ScanRules) -> Option<Sidecar> {
    let is_cover = |f: &ScannedFile| {
        f.kind == Kind::Photo
            && split_ext(last_segment(&f.rel))
                .0
                .eq_ignore_ascii_case(COVER_STEM)
    };
    let cover = pick(files.extract_if(.., |f| is_cover(f)));
    if rules.video_stills {
        attach_stills(files);
    }
    cover
}

fn attach_stills(files: &mut Vec<ScannedFile>) {
    let videos: HashSet<String> = files
        .iter()
        .filter(|f| f.kind == Kind::Video)
        .map(|f| split_ext(last_segment(&f.rel)).0.to_owned())
        .collect();
    if videos.is_empty() {
        return;
    }
    let mut stills: HashMap<String, Vec<ScannedFile>> = HashMap::new();
    for image in files.extract_if(.., |f| {
        f.kind == Kind::Photo && videos.contains(split_ext(last_segment(&f.rel)).0)
    }) {
        let stem = split_ext(last_segment(&image.rel)).0.to_owned();
        stills.entry(stem).or_default().push(image);
    }
    let stills: HashMap<String, Sidecar> = stills
        .into_iter()
        .filter_map(|(stem, images)| Some((stem, pick(images.into_iter())?)))
        .collect();
    for video in files.iter_mut().filter(|f| f.kind == Kind::Video) {
        video.still = stills.get(split_ext(last_segment(&video.rel)).0).cloned();
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn file(rel: &str) -> ScannedFile {
        ScannedFile {
            rel: rel.to_owned(),
            kind: Kind::from_path(Path::new(rel)).expect("media extension"),
            size: 1,
            stamp: None,
            btime_ns: None,
            still: None,
        }
    }

    fn names(files: &[ScannedFile]) -> Vec<&str> {
        files.iter().map(|f| last_segment(&f.rel)).collect()
    }

    fn still(files: &[ScannedFile], name: &str) -> Option<String> {
        let f = files.iter().find(|f| last_segment(&f.rel) == name)?;
        f.still.as_ref().map(|s| s.name.to_string())
    }

    #[test]
    fn folder_cover_is_taken_out_whatever_its_case() {
        let mut files = vec![file("d/a.mp4"), file("d/Cover.PNG"), file("d/cover.jpg")];
        let cover = split(&mut files, ScanRules::default()).unwrap();
        assert_eq!(&*cover.name, "cover.jpg", "jpg is preferred");
        assert_eq!(names(&files), ["a.mp4"]);
    }

    #[test]
    fn same_name_images_become_the_video_still() {
        let mut files = vec![
            file("d/clip.mp4"),
            file("d/clip.webp"),
            file("d/clip.jpeg"),
            file("d/clip.part.png"),
            file("d/photo.jpg"),
            file("d/other.mkv"),
        ];
        assert!(split(&mut files, ScanRules::default()).is_none());
        assert_eq!(
            names(&files),
            ["clip.mp4", "clip.part.png", "photo.jpg", "other.mkv"]
        );
        assert_eq!(still(&files, "clip.mp4").as_deref(), Some("clip.jpeg"));
        assert_eq!(still(&files, "other.mkv"), None);
    }

    #[test]
    fn stills_are_matched_by_exact_stem_and_shared_by_videos() {
        let mut files = vec![
            file("Clip.mp4"),
            file("clip.jpg"),
            file("a.mp4"),
            file("a.mkv"),
            file("a.png"),
        ];
        split(&mut files, ScanRules::default());
        assert_eq!(names(&files), ["Clip.mp4", "clip.jpg", "a.mp4", "a.mkv"]);
        assert_eq!(still(&files, "Clip.mp4"), None);
        assert_eq!(still(&files, "a.mp4").as_deref(), Some("a.png"));
        assert_eq!(still(&files, "a.mkv").as_deref(), Some("a.png"));
    }

    #[test]
    fn stills_can_be_switched_off_but_covers_cannot() {
        let mut files = vec![file("clip.mp4"), file("clip.jpg"), file("cover.webp")];
        let cover = split(
            &mut files,
            ScanRules {
                video_stills: false,
            },
        );
        assert_eq!(cover.unwrap().name.as_ref(), "cover.webp");
        assert_eq!(names(&files), ["clip.mp4", "clip.jpg"]);
        assert_eq!(still(&files, "clip.mp4"), None);
    }

    #[test]
    fn photos_alone_are_left_alone() {
        let mut files = vec![file("a.jpg"), file("a.png")];
        split(&mut files, ScanRules::default());
        assert_eq!(names(&files), ["a.jpg", "a.png"]);
    }
}
