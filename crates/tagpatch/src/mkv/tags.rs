//! Matroska `Tags`: reading the global tags into a key -> values map and editing
//! them without disturbing anything else.
//!
//! Editing works on the *raw* child elements (not on a typed re-encode), so every
//! element we do not change keeps its exact bytes: other `Tag`s, `Targets`,
//! nested `SimpleTag`s, languages, binaries, unknown elements. Only the
//! `SimpleTag`s of the keys being written are replaced, and a replaced
//! `SimpleTag` keeps its language / default flag / nested tags (just its
//! `TagString` changes). New `SimpleTag`s are encoded with `mkv-element`.

use std::collections::{BTreeMap, HashMap};

use mkv_element::io::blocking_impl::WriteTo;
use mkv_element::prelude::*;

use super::ebml::{self, bad, body_of, id, scan_slice, whole_of};
use crate::Result as Res;

/// The `TargetTypeValue` we write to (ALBUM / MOVIE / EPISODE level).
pub const WRITE_LEVEL: u64 = 50;

/// What a `Targets` element points at.
#[derive(Debug, Default, Clone)]
pub struct Target {
    /// `TargetTypeValue` (50 when missing, the Matroska default).
    pub level: u64,
    /// Every `TagTrackUID`.
    pub track_uids: Vec<u64>,
    /// Any Edition / Chapter / Attachment UID present.
    pub other_uids: bool,
}

impl Target {
    /// Applies to the Segment as a whole: no UIDs of any kind.
    pub fn is_global(&self) -> bool {
        self.track_uids.is_empty() && !self.other_uids
    }
}

fn parse_target(tag_body: &[u8]) -> Option<Target> {
    let kids = scan_slice(tag_body).ok()?;
    let t = kids.iter().find(|e| e.id == id::TARGETS)?;
    let tb = body_of(tag_body, t).ok()?;
    let mut out = Target {
        level: WRITE_LEVEL,
        ..Target::default()
    };
    for e in scan_slice(tb).ok()? {
        let b = body_of(tb, &e).ok()?;
        match e.id {
            id::TARGET_TYPE_VALUE => out.level = ebml::read_uint(b),
            id::TAG_TRACK_UID => out.track_uids.push(ebml::read_uint(b)),
            id::TAG_EDITION_UID | id::TAG_CHAPTER_UID | id::TAG_ATTACHMENT_UID => {
                out.other_uids = true
            }
            _ => {}
        }
    }
    Some(out)
}

/// Top-level `SimpleTag`s of a `Tag` body: `(UPPER-CASED NAME, string value)`.
fn simple_tags(tag_body: &[u8]) -> Simple {
    let Ok(kids) = scan_slice(tag_body) else {
        return Vec::new();
    };
    kids.iter()
        .filter(|e| e.id == id::SIMPLE_TAG)
        .filter_map(|e| {
            let sb = body_of(tag_body, e).ok()?;
            let name = ebml::read_text(ebml::find_child(sb, id::TAG_NAME)?);
            let value = ebml::find_child(sb, id::TAG_STRING).map(ebml::read_text);
            Some((name.to_uppercase(), value))
        })
        .collect()
}

/// A tag's top-level SimpleTags: `(UPPER-CASED NAME, string value)`.
type Simple = Vec<(String, Option<String>)>;

/// Collects tags from the bodies of a file's `Tags` elements.
///
/// Feed it every `Tags` body with [`add_tags_body`](Self::add_tags_body)
/// (a file may have several), then take the result with
/// [`into_values`](Self::into_values). Malformed parts are skipped: reading
/// tags is best-effort and never fails.
#[derive(Debug, Default, Clone)]
pub struct TagsRead {
    /// Global tags, in file order, with their level.
    globals: Vec<(u64, Simple)>,
    /// `BPS` statistics tags per track UID (the bitrate that muxers such as
    /// mkvmerge store in a tag aimed at one track).
    pub track_bps: HashMap<u64, u64>,
}

impl TagsRead {
    /// Adds the tags of one `Tags` element body (a leading CRC-32 is
    /// skipped, not checked).
    pub fn add_tags_body(&mut self, body: &[u8]) {
        let (_, body) = ebml::strip_crc(body);
        let Ok(kids) = scan_slice(body) else { return };
        for k in kids.iter().filter(|k| k.id == id::TAG) {
            let Ok(tb) = body_of(body, k) else { continue };
            let (_, tb) = ebml::strip_crc(tb);
            let Some(target) = parse_target(tb) else {
                continue;
            };
            let simple = simple_tags(tb);
            if target.is_global() {
                self.globals.push((target.level, simple));
            } else if let [uid] = target.track_uids[..]
                && !target.other_uids
            {
                for (name, value) in simple {
                    if name == "BPS"
                        && let Some(bps) = value.and_then(|v| v.trim().parse::<u64>().ok())
                    {
                        self.track_bps.insert(uid, bps);
                    }
                }
            }
        }
    }

    /// Flattens the global tags into `UPPER-CASED NAME -> values`. For each key
    /// the values come from one tag only: the level-50 tag (what [`plan`] writes)
    /// if it has a non-blank value, otherwise the first global tag that has one.
    ///
    /// [`plan`]: super::plan
    pub fn into_values(self) -> BTreeMap<String, Vec<String>> {
        let mut raw = BTreeMap::new();
        let mut order: Vec<&(u64, Simple)> = self.globals.iter().collect();
        order.sort_by_key(|(level, _)| *level != WRITE_LEVEL); // stable: file order otherwise
        for (_, simple) in order {
            let mut seen_here: Vec<&str> = Vec::new();
            for (name, _) in simple {
                if raw.contains_key(name) || seen_here.contains(&name.as_str()) {
                    continue;
                }
                seen_here.push(name.as_str());
                let values: Vec<String> = simple
                    .iter()
                    .filter(|(n, v)| n == name && v.is_some())
                    .filter_map(|(_, v)| v.clone())
                    .collect();
                if values.iter().any(|v| !v.trim().is_empty()) {
                    raw.insert(name.clone(), values);
                }
            }
        }
        raw
    }
}

// ------------------------------------------------------------------ editing

/// One child element of a Tag / SimpleTag body, kept as raw bytes.
struct Part {
    id: u32,
    bytes: Vec<u8>,
}

fn split(body: &[u8]) -> Res<Vec<Part>> {
    scan_slice(body)?
        .iter()
        .map(|e| {
            Ok(Part {
                id: e.id,
                bytes: whole_of(body, e)?.to_vec(),
            })
        })
        .collect()
}

fn join(parts: &[Part]) -> Vec<u8> {
    parts.iter().flat_map(|p| p.bytes.iter().copied()).collect()
}

/// The body of a part (empty if it does not parse, which `split` rules out).
fn part_body(p: &Part) -> &[u8] {
    ebml::scan_slice(&p.bytes)
        .ok()
        .and_then(|v| v.first().copied())
        .and_then(|e| body_of(&p.bytes, &e).ok())
        .unwrap_or_default()
}

fn simple_name(p: &Part) -> Option<String> {
    if p.id != id::SIMPLE_TAG {
        return None;
    }
    Some(ebml::read_text(ebml::find_child(part_body(p), id::TAG_NAME)?).to_uppercase())
}

fn encode<T: WriteTo>(t: &T) -> Res<Vec<u8>> {
    let mut v = Vec::new();
    t.write_to(&mut v)
        .map_err(|e| bad(format!("encoding Matroska element: {e}")))?;
    Ok(v)
}

fn new_simple_tag(key: &str, value: &str) -> Res<Vec<u8>> {
    encode(&SimpleTag {
        tag_name: TagName(key.to_owned()),
        tag_language: TagLanguage("und".to_owned()),
        tag_default: TagDefault(1),
        tag_string: Some(TagString(value.to_owned())),
        ..SimpleTag::default()
    })
}

/// `old` with its string replaced by `value`; everything else in it is kept.
fn with_string(old: &Part, value: &str) -> Res<Part> {
    let (crc, body) = ebml::strip_crc(part_body(old));
    let kids = split(body)?;
    let current = kids
        .iter()
        .find(|k| k.id == id::TAG_STRING)
        .map(|k| ebml::read_text(part_body(k)));
    let has_binary = kids.iter().any(|k| k.id == id::TAG_BINARY);
    if current.as_deref() == Some(value) && !has_binary {
        return Ok(Part {
            id: old.id,
            bytes: old.bytes.clone(),
        });
    }
    let new_string = encode(&TagString(value.to_owned()))?;
    let mut out: Vec<u8> = Vec::new();
    let mut placed = false;
    for k in &kids {
        match k.id {
            id::TAG_STRING | id::TAG_BINARY => {
                if !placed {
                    out.extend_from_slice(&new_string);
                    placed = true;
                }
            }
            // keep the string before any nested SimpleTag if it had no slot yet
            id::SIMPLE_TAG if !placed => {
                out.extend_from_slice(&new_string);
                placed = true;
                out.extend_from_slice(&k.bytes);
            }
            _ => out.extend_from_slice(&k.bytes),
        }
    }
    if !placed {
        out.extend_from_slice(&new_string);
    }
    Ok(Part {
        id: old.id,
        bytes: ebml::master_bytes(id::SIMPLE_TAG, &out, crc)?,
    })
}

/// Sets `key` to `values` (replacing, in place, the existing top-level SimpleTags
/// of that name) or removes it (`values == None`).
fn set_key(parts: &mut Vec<Part>, key: &str, values: Option<&[String]>) -> Res<()> {
    let old = std::mem::take(parts);
    // One pass to name every part: a tag made of a million SimpleTags of one
    // name must not make this quadratic.
    let matches: Vec<bool> = old
        .iter()
        .map(|p| simple_name(p).as_deref() == Some(key))
        .collect();
    let mut replacement: Vec<Part> = Vec::new();
    if let Some(values) = values {
        let mut existing = old
            .iter()
            .zip(&matches)
            .filter(|(_, m)| **m)
            .map(|(p, _)| p);
        for v in values {
            replacement.push(match existing.next() {
                Some(p) => with_string(p, v)?,
                None => Part {
                    id: id::SIMPLE_TAG,
                    bytes: new_simple_tag(key, v)?,
                },
            });
        }
    }
    // The new SimpleTags take the place of the first old one (or go last).
    let mut replacement = Some(replacement);
    let mut out = Vec::with_capacity(old.len());
    for (p, m) in old.into_iter().zip(matches) {
        if !m {
            out.push(p);
        } else if let Some(r) = replacement.take() {
            out.extend(r);
        }
    }
    if let Some(r) = replacement.take() {
        out.extend(r);
    }
    *parts = out;
    Ok(())
}

/// What to do to the global tags of a file.
///
/// Keys are Matroska tag names; they are compared and written upper-cased.
/// The last call for a key wins: `set` after `clear` sets, `clear` after `set`
/// clears.
#[derive(Debug, Default, Clone)]
pub struct TagEdit {
    /// `(KEY, values)` written to the level-50 global tag, in order.
    sets: Vec<(String, Vec<String>)>,
    /// Keys removed from every global tag.
    clears: Vec<String>,
}

impl TagEdit {
    /// Sets `key` on the level-50 global tag (created when missing) to one
    /// `SimpleTag` per value. Existing `SimpleTag`s of that name in that tag are
    /// replaced in place and keep their language, default flag and nested tags;
    /// the same key in other tags is left alone. No values means [`clear`].
    ///
    /// [`clear`]: Self::clear
    pub fn set<I, S>(&mut self, key: &str, values: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let key = key.to_uppercase();
        let values: Vec<String> = values.into_iter().map(Into::into).collect();
        if values.is_empty() {
            return self.clear(&key);
        }
        self.clears.retain(|k| *k != key);
        self.sets.retain(|(k, _)| *k != key);
        self.sets.push((key, values));
        self
    }

    /// Removes `key` from every global tag.
    pub fn clear(&mut self, key: &str) -> &mut Self {
        let key = key.to_uppercase();
        self.sets.retain(|(k, _)| *k != key);
        if !self.clears.contains(&key) {
            self.clears.push(key);
        }
        self
    }

    /// Whether the edit sets and clears nothing.
    pub fn is_empty(&self) -> bool {
        self.sets.is_empty() && self.clears.is_empty()
    }

    /// Whether some key gets a value (so a level-50 tag must exist).
    pub(crate) fn needs_target_tag(&self) -> bool {
        !self.sets.is_empty()
    }

    /// Edits one `Tag` body. `is_target` marks the level-50 global tag that
    /// receives the writes. `None` means "unchanged".
    pub(crate) fn edit_tag(&self, tag_body: &[u8], is_target: bool) -> Res<Option<Vec<u8>>> {
        let (crc, inner) = ebml::strip_crc(tag_body);
        let Some(target) = parse_target(inner) else {
            return Ok(None);
        };
        if !target.is_global() {
            return Ok(None);
        }
        let mut parts = split(inner)?;
        let before = join(&parts);
        for key in &self.clears {
            // Removing a name that is not there is a no-op.
            set_key(&mut parts, key, None)?;
        }
        if is_target {
            for (key, values) in &self.sets {
                set_key(&mut parts, key, Some(values))?;
            }
        }
        let after = join(&parts);
        if after == before {
            return Ok(None);
        }
        Ok(Some(ebml::master_bytes(id::TAG, &after, crc)?))
    }

    /// A brand new level-50 `Tag` holding the writes that set values.
    pub(crate) fn new_target_tag(&self) -> Res<Vec<u8>> {
        let mut simple = Vec::new();
        for (key, values) in &self.sets {
            for v in values {
                simple.push(SimpleTag {
                    tag_name: TagName(key.clone()),
                    tag_language: TagLanguage("und".to_owned()),
                    tag_default: TagDefault(1),
                    tag_string: Some(TagString(v.clone())),
                    ..SimpleTag::default()
                });
            }
        }
        encode(&Tag {
            targets: Targets {
                target_type_value: TargetTypeValue(WRITE_LEVEL),
                target_type: Some(TargetType("MOVIE".to_owned())),
                ..Targets::default()
            },
            simple_tag: simple,
            ..Tag::default()
        })
    }
}

/// Position of the level-50 global tag among the `Tag` children of a Tags body.
pub(crate) fn find_target_tag(tags_body: &[u8]) -> Option<usize> {
    let (_, body) = ebml::strip_crc(tags_body);
    let kids = scan_slice(body).ok()?;
    kids.iter().position(|k| {
        k.id == id::TAG
            && body_of(body, k)
                .ok()
                .and_then(|b| parse_target(ebml::strip_crc(b).1))
                .is_some_and(|t| t.is_global() && t.level == WRITE_LEVEL)
    })
}

/// Rewrites a whole Tags body. `target` is the child index of the level-50 tag;
/// `append` is an encoded new `Tag` to add. Returns `None` when nothing changed.
pub(crate) fn edit_tags_body(
    tags_body: &[u8],
    edit: &TagEdit,
    target: Option<usize>,
    append: Option<Vec<u8>>,
) -> Res<Option<Vec<u8>>> {
    let (crc, body) = ebml::strip_crc(tags_body);
    let kids = scan_slice(body)?;
    let mut out = Vec::with_capacity(body.len().saturating_add(256));
    let mut changed = false;
    for (i, k) in kids.iter().enumerate() {
        let whole = whole_of(body, k)?;
        if k.id == id::TAG
            && let Some(new) = edit.edit_tag(body_of(body, k)?, Some(i) == target)?
        {
            out.extend_from_slice(&new);
            changed = true;
        } else {
            out.extend_from_slice(whole);
        }
    }
    if let Some(a) = append {
        out.extend_from_slice(&a);
        changed = true;
    }
    if !changed {
        return Ok(None);
    }
    Ok(Some(ebml::master_bytes(id::TAGS, &out, crc)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(key: &str, values: Option<Vec<&str>>) -> TagEdit {
        let mut e = TagEdit::default();
        match values {
            Some(v) => e.set(key, v),
            None => e.clear(key),
        };
        e
    }

    fn tag(level: u64, simple: &[(&str, &str)]) -> Vec<u8> {
        encode(&Tag {
            targets: Targets {
                target_type_value: TargetTypeValue(level),
                ..Targets::default()
            },
            simple_tag: simple
                .iter()
                .map(|(k, v)| SimpleTag {
                    tag_name: TagName((*k).into()),
                    tag_string: Some(TagString((*v).into())),
                    ..SimpleTag::default()
                })
                .collect(),
            ..Tag::default()
        })
        .unwrap()
    }

    #[test]
    fn replaces_in_place_and_keeps_siblings_and_nesting() {
        let nested = SimpleTag {
            tag_name: TagName("TITLE".into()),
            tag_string: Some(TagString("old".into())),
            simple_tag: vec![SimpleTag {
                tag_name: TagName("SORT_WITH".into()),
                tag_string: Some(TagString("sorty".into())),
                ..SimpleTag::default()
            }],
            ..SimpleTag::default()
        };
        let t = encode(&Tag {
            targets: Targets::default(),
            simple_tag: vec![
                SimpleTag {
                    tag_name: TagName("A".into()),
                    tag_string: Some(TagString("1".into())),
                    ..SimpleTag::default()
                },
                nested,
                SimpleTag {
                    tag_name: TagName("B".into()),
                    tag_binary: Some(TagBinary(vec![1u8, 2, 3].into())),
                    ..SimpleTag::default()
                },
            ],
            ..Tag::default()
        })
        .unwrap();
        let body = ebml::body_of(&t, &scan_slice(&t).unwrap()[0])
            .unwrap()
            .to_vec();
        let new = edit("TITLE", Some(vec!["new"]))
            .edit_tag(&body, true)
            .unwrap()
            .unwrap();

        let mut read = TagsRead::default();
        read.add_tags_body(&new); // a Tags body is just a run of Tag elements
        let raw = read.into_values();
        assert_eq!(raw["TITLE"], ["new"]);
        assert_eq!(raw["A"], ["1"]);
        // the nested sort tag and the binary tag survived byte-for-byte
        let hay = String::from_utf8_lossy(&new);
        assert!(hay.contains("SORT_WITH") && hay.contains("sorty"));
        assert!(new.windows(3).any(|w| w == [1, 2, 3]));
        // order preserved: A, TITLE, B
        let pa = hay.find('A').unwrap();
        let pt = hay.find("TITLE").unwrap();
        assert!(pa < pt);
    }

    #[test]
    fn clearing_removes_everywhere_global_but_not_targeted_tags() {
        let g50 = tag(50, &[("TITLE", "a"), ("X", "keep")]);
        let g30 = tag(30, &[("TITLE", "b")]);
        let edit = edit("TITLE", None);
        for t in [&g50, &g30] {
            let body = ebml::body_of(t, &scan_slice(t).unwrap()[0])
                .unwrap()
                .to_vec();
            let new = edit.edit_tag(&body, false).unwrap().unwrap();
            assert!(!String::from_utf8_lossy(&new).contains("TITLE"));
        }
    }

    #[test]
    fn unchanged_tags_are_reported_as_unchanged() {
        let g = tag(50, &[("TITLE", "same")]);
        let body = ebml::body_of(&g, &scan_slice(&g).unwrap()[0])
            .unwrap()
            .to_vec();
        assert!(
            edit("TITLE", Some(vec!["same"]))
                .edit_tag(&body, true)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn multi_values_become_repeated_simple_tags() {
        let g = tag(50, &[("ACTOR", "x")]);
        let body = ebml::body_of(&g, &scan_slice(&g).unwrap()[0])
            .unwrap()
            .to_vec();
        let new = edit("ACTOR", Some(vec!["a", "b", "c"]))
            .edit_tag(&body, true)
            .unwrap()
            .unwrap();
        let mut read = TagsRead::default();
        read.add_tags_body(&new); // a Tags body is just a run of Tag elements
        assert_eq!(read.into_values()["ACTOR"], ["a", "b", "c"]);
    }

    #[test]
    fn level_50_wins_and_track_tags_only_feed_bps() {
        let g30 = tag(30, &[("TITLE", "thirty"), ("ARTIST", "only-here")]);
        let g50 = tag(50, &[("TITLE", "fifty")]);
        let track = encode(&Tag {
            targets: Targets {
                tag_track_uid: vec![TagTrackUid(7)],
                ..Targets::default()
            },
            simple_tag: vec![
                SimpleTag {
                    tag_name: TagName("BPS".into()),
                    tag_string: Some(TagString("123456".into())),
                    ..SimpleTag::default()
                },
                SimpleTag {
                    tag_name: TagName("TITLE".into()),
                    tag_string: Some(TagString("track".into())),
                    ..SimpleTag::default()
                },
            ],
            ..Tag::default()
        })
        .unwrap();
        let mut read = TagsRead::default();
        read.add_tags_body(&[g30, g50, track].concat());
        assert_eq!(read.track_bps[&7], 123456);
        let raw = read.into_values();
        assert_eq!(raw["TITLE"], ["fifty"]);
        assert_eq!(raw["ARTIST"], ["only-here"]);
    }
}
