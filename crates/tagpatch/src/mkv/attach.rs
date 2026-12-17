//! Matroska attachments: listing them and encoding new ones.
//!
//! Attachments can be big (fonts), so they are walked header-by-header: only the
//! small descriptive fields are read; `FileData` is read only when asked for.

use std::collections::HashSet;
use std::io::{Read, Seek};

use mkv_element::io::blocking_impl::WriteTo;
use mkv_element::prelude::*;

use super::ebml::{self, Elem, bad, id, read_body, scan_known};
use crate::{Error, Result as Res};

/// Longest name / media type read from an attachment.
const SMALL: u64 = 64 * 1024;

/// The descriptive fields of one `AttachedFile`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttFile {
    /// `FileName`, or empty when missing.
    pub name: String,
    /// `FileMediaType`, or empty when missing.
    pub mime: String,
    /// `FileUID`, when present.
    pub uid: Option<u64>,
    /// Where the `FileData` element is; read it with [`read_file_data`].
    pub data: Option<Elem>,
}

/// The children of an `Attachments` element.
#[derive(Debug, Clone)]
pub struct Attachments {
    /// A leading CRC-32 child (recomputed when we rewrite the element).
    pub has_crc: bool,
    /// Every child except the CRC-32, in file order.
    pub children: Vec<Elem>,
    /// Parsed view of the `AttachedFile` children (same order, `None` for other ids).
    pub files: Vec<Option<AttFile>>,
}

/// Lists the children of the `Attachments` element `elem` (as found by
/// [`scan_file`](super::ebml::scan_file)), reading headers and small fields only.
///
/// # Errors
///
/// [`Error::Io`] if reading fails, and [`Error::Malformed`] if the element's
/// children (or an `AttachedFile`'s) do not parse, or a name or media type is
/// longer than 64 KiB.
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

/// The `FileData` of an attachment (`None` if it has none), refusing data
/// larger than `limit` bytes.
///
/// # Errors
///
/// As [`ebml::read_body`].
pub fn read_file_data<R: Read + Seek>(r: &mut R, f: &AttFile, limit: u64) -> Res<Option<Vec<u8>>> {
    match f.data {
        Some(data) => Ok(Some(read_body(r, &data, limit)?)),
        None => Ok(None),
    }
}

/// A random-looking, non-zero FileUID that no existing attachment uses.
pub(crate) fn fresh_uid(taken: &HashSet<u64>) -> u64 {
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

/// An attachment to add with [`Edit::add_attachment`](super::Edit::add_attachment).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAttachment {
    /// `FileName`. Must not be empty.
    pub name: String,
    /// `FileMediaType`, such as `image/jpeg`. Must not be empty.
    pub media_type: String,
    /// `FileDescription`, if any.
    pub description: Option<String>,
    /// `FileData`.
    pub data: Vec<u8>,
}

/// The encoded `AttachedFile` element, with a fresh UID not in `taken`.
pub(crate) fn encode_attached_file(a: &NewAttachment, taken: &HashSet<u64>) -> Res<Vec<u8>> {
    if a.name.is_empty() || a.media_type.is_empty() {
        return Err(Error::InvalidEdit(
            "an attachment needs a name and a media type".into(),
        ));
    }
    let el = AttachedFile {
        file_description: a.description.clone().map(FileDescription),
        file_name: FileName(a.name.clone()),
        file_media_type: FileMediaType(a.media_type.clone()),
        file_data: FileData(a.data.clone().into()),
        file_uid: FileUid(fresh_uid(taken)),
        ..AttachedFile::default()
    };
    let mut out = Vec::with_capacity(a.data.len().saturating_add(128));
    el.write_to(&mut out)
        .map_err(|e| bad(format!("encoding an attachment: {e}")))?;
    Ok(out)
}
