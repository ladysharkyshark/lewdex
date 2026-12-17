//! Matroska attachments: finding the cover and building a new cover attachment.
//!
//! Attachments can be big (fonts), so they are walked header-by-header: only the
//! small descriptive fields are read; `FileData` is read only for the cover.

use std::collections::HashSet;
use std::io::{Read, Seek};

use mkv_element::io::blocking_impl::WriteTo;
use mkv_element::prelude::*;

use super::mkv_ebml::{self as ebml, Elem, Res, bad, id, read_body, scan_known};
use crate::meta::{MetaError, cover::sniff_mime, model::Cover};

const SMALL: u64 = 64 * 1024;

#[derive(Debug)]
pub struct AttFile {
    pub name: String,
    pub mime: String,
    pub uid: Option<u64>,
    pub data: Option<Elem>,
}

pub struct Attachments {
    /// A leading CRC-32 child (recomputed when we rewrite the element).
    pub has_crc: bool,
    /// Every child except the CRC-32, in file order.
    pub children: Vec<Elem>,
    /// Parsed view of the `AttachedFile` children (same order, `None` for other ids).
    pub files: Vec<Option<AttFile>>,
}

pub fn read_attachments<R: Read + Seek>(r: &mut R, elem: Elem) -> Res<Attachments> {
    let mut children = scan_known(r, elem.body(), elem.end())?;
    let has_crc = children
        .first()
        .is_some_and(|c| c.id == id::CRC32 && c.size == 4);
    if has_crc {
        children.remove(0);
    }
    let mut files = Vec::with_capacity(children.len());
    for c in &children {
        if c.id != id::ATTACHED_FILE {
            files.push(None);
            continue;
        }
        let mut f = AttFile {
            name: String::new(),
            mime: String::new(),
            uid: None,
            data: None,
        };
        for k in scan_known(r, c.body(), c.end())? {
            match k.id {
                id::FILE_NAME => f.name = ebml::read_text(&read_body(r, &k, SMALL)?),
                id::FILE_MEDIA_TYPE => f.mime = ebml::read_text(&read_body(r, &k, SMALL)?),
                id::FILE_UID => f.uid = Some(ebml::read_uint(&read_body(r, &k, SMALL)?)),
                id::FILE_DATA => f.data = Some(k),
                _ => {}
            }
        }
        files.push(Some(f));
    }
    Ok(Attachments {
        has_crc,
        children,
        files,
    })
}

/// Any attachment named `cover.<something>` is "the cover" for editing purposes.
pub fn is_cover_name(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("cover.")
}

/// The attachment shown as the cover: `cover.webp`, then `cover.jpg/.jpeg/.png`,
/// then any other `cover.*` image. First match in file order within a tier.
pub fn pick_cover(a: &Attachments) -> Option<&AttFile> {
    let files: Vec<&AttFile> = a.files.iter().flatten().collect();
    let lower = |f: &AttFile| f.name.to_ascii_lowercase();
    let tiers: [&dyn Fn(&AttFile) -> bool; 3] = [
        &|f| lower(f) == "cover.webp",
        &|f| matches!(lower(f).as_str(), "cover.jpg" | "cover.jpeg" | "cover.png"),
        &|f| is_cover_name(&f.name) && f.mime.to_ascii_lowercase().starts_with("image/"),
    ];
    tiers
        .iter()
        .find_map(|t| files.iter().copied().find(|f| t(f)))
}

/// The cover bytes (`FileData` of the chosen attachment).
pub fn read_cover<R: Read + Seek>(r: &mut R, f: &AttFile) -> Res<Option<Cover>> {
    let Some(data) = f.data else { return Ok(None) };
    let bytes = read_body(r, &data, 1 << 31)?;
    let mime = sniff_mime(&bytes).map(str::to_owned).or_else(|| {
        f.mime
            .to_ascii_lowercase()
            .starts_with("image/")
            .then(|| f.mime.clone())
    });
    Ok(mime.map(|mime| Cover { mime, bytes }))
}

/// A random-looking, non-zero FileUID that no existing attachment uses.
pub fn fresh_uid(taken: &HashSet<u64>) -> u64 {
    use std::hash::{BuildHasher, Hasher};
    use std::time::SystemTime;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    for salt in 0u64.. {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(now);
        h.write_u64(salt);
        let v = h.finish();
        if v != 0 && !taken.contains(&v) {
            return v;
        }
    }
    unreachable!("an unbounded loop returns")
}

/// A new `AttachedFile` element for the cover, first-class per the Matroska
/// attachment guidelines (`cover.<ext>`), described as "Cover".
pub fn new_cover_element(cover: &Cover, taken: &HashSet<u64>) -> Res<Vec<u8>> {
    let ext = match cover.mime.as_str() {
        "image/webp" => "webp",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        other => return Err(MetaError::Invalid(format!("cannot store a {other} cover"))),
    };
    let el = AttachedFile {
        file_description: Some(FileDescription("Cover".to_owned())),
        file_name: FileName(format!("cover.{ext}")),
        file_media_type: FileMediaType(cover.mime.clone()),
        file_data: FileData(cover.bytes.clone().into()),
        file_uid: FileUid(fresh_uid(taken)),
        ..AttachedFile::default()
    };
    let mut out = Vec::with_capacity(cover.bytes.len() + 128);
    el.write_to(&mut out)
        .map_err(|e| bad(format!("encoding the cover attachment: {e}")))?;
    Ok(out)
}
