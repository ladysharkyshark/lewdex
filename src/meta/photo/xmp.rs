//! XMP reading and writing on top of `xmpkit`.
//!
//! Verified against the xmpkit 0.1.6 source:
//! * `XmpFile::open_with(path, XmpOptions::default().for_update())` is required
//!   before `put_xmp` + `save(dst)`; `save` writes a complete new file.
//! * `get_property` returns `XmpValue::Array` of strings for Seq/Bag/Alt (the array
//!   kind and `xml:lang` are not exposed), `get_localized_text` handles Alt.
//! * `append_array_item` creates a Seq, `set_property(.., XmpValue::Array)` a Bag,
//!   `set_localized_text` an Alt.

use std::{panic::AssertUnwindSafe, path::Path};

use xmpkit::{XmpError, XmpFile, XmpMeta, XmpOptions, XmpValue, ns};

use super::super::{
    MetaError,
    normalize::{Raw, RawWrite},
};

/// `dc:title` -> (namespace URI, local name). Only the XMP namespaces we own;
/// `exif:` / `png:` keys are *not* XMP properties here.
fn split(key: &str) -> Option<(&'static str, &str)> {
    let (prefix, local) = key.split_once(':')?;
    let uri = match prefix {
        "dc" => ns::DC,
        "xmp" => ns::XMP,
        "photoshop" => ns::PHOTOSHOP,
        _ => return None,
    };
    Some((uri, local))
}

fn xmp_err(e: XmpError) -> MetaError {
    match e {
        XmpError::NotSupported(m) => {
            MetaError::Invalid(format!("cannot store this metadata in the file: {m}"))
        }
        e => MetaError::Parse(format!("XMP: {e}")),
    }
}

/// Runs xmpkit code, turning a panic on a malformed file into an error.
fn guarded<T>(f: impl FnOnce() -> Result<T, MetaError>) -> Result<T, MetaError> {
    std::panic::catch_unwind(AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(MetaError::Parse("XMP parser failed on this file".into())))
}

/// The file's XMP packet. `Ok(None)`: the file has none.
pub fn read(path: &Path) -> Result<Option<XmpMeta>, MetaError> {
    guarded(|| {
        let mut f = XmpFile::new();
        f.open(path).map_err(xmp_err)?;
        Ok(f.get_xmp().cloned())
    })
}

/// Collects every XMP key mentioned by `keys` into `raw`.
pub fn to_raw<'a>(meta: &XmpMeta, keys: impl IntoIterator<Item = &'a &'static str>, raw: &mut Raw) {
    for key in keys {
        let Some((uri, local)) = split(key) else {
            continue;
        };
        let values = values_of(meta, uri, local);
        if !values.is_empty() {
            raw.insert((*key).to_owned(), values);
        }
    }
}

fn values_of(meta: &XmpMeta, uri: &str, local: &str) -> Vec<String> {
    if uri == ns::DC
        && matches!(local, "title" | "description")
        && let Some((v, _lang)) = meta.get_localized_text(uri, local, "", "x-default")
    {
        return vec![v];
    }
    fn text(v: XmpValue) -> Option<String> {
        match v {
            XmpValue::String(s) | XmpValue::DateTime(s) => Some(s),
            XmpValue::Integer(i) => Some(i.to_string()),
            _ => None,
        }
    }
    match meta.get_property(uri, local) {
        Some(XmpValue::Array(items)) => items.into_iter().filter_map(text).collect(),
        Some(v) => text(v).into_iter().collect(),
        None => Vec::new(),
    }
}

/// Whether `key` is an XMP property we may delete (as opposed to EXIF / PNG text).
pub fn is_xmp_key(key: &str) -> bool {
    split(key).is_some()
}

/// XML 1.0 cannot hold most control characters, and the serializer does not
/// escape them: refuse instead of writing a packet nobody can parse.
fn check_text(w: &RawWrite) -> Result<(), MetaError> {
    let bad = |c: char| {
        (c < ' ' && !matches!(c, '\t' | '\n'))
            || matches!(c, '\u{7f}'..='\u{9f}' | '\u{fffe}' | '\u{ffff}')
    };
    if w.values.iter().flatten().any(|v| v.chars().any(bad)) {
        return Err(MetaError::Invalid(format!(
            "{:?} contains control characters that cannot be stored",
            w.field
        )));
    }
    Ok(())
}

/// Applies one planned write to the packet. Only XMP keys are touched.
fn apply(meta: &mut XmpMeta, w: &RawWrite) -> Result<(), MetaError> {
    let (uri, local) = split(w.key)
        .filter(|(uri, _)| *uri == ns::DC)
        .ok_or_else(|| MetaError::Invalid(format!("{} is not a writable XMP key", w.key)))?;
    // Whatever form the property had (plain string, Seq instead of Alt, ...) is
    // replaced by the canonical one.
    meta.delete_property(uri, local).map_err(xmp_err)?;
    match &w.values {
        None => {
            // Only XMP fallbacks; EXIF / PNG text are read-only.
            for k in w.also_remove {
                if let Some((u, l)) = split(k) {
                    meta.delete_property(u, l).map_err(xmp_err)?;
                }
            }
        }
        Some(values) => match local {
            "title" | "description" => meta
                .set_localized_text(uri, local, "", "x-default", &values.join("\n"))
                .map_err(xmp_err)?,
            "creator" | "date" => {
                for v in values {
                    meta.append_array_item(uri, local, XmpValue::String(v.clone()))
                        .map_err(xmp_err)?;
                }
            }
            "subject" => meta
                .set_property(
                    uri,
                    local,
                    XmpValue::Array(values.iter().cloned().map(XmpValue::String).collect()),
                )
                .map_err(xmp_err)?,
            _ => meta
                .set_property(uri, local, XmpValue::String(values.join("\n")))
                .map_err(xmp_err)?,
        },
    }
    Ok(())
}

/// Writes `src` with the planned changes to `dst`. With nothing to change the
/// file is copied byte for byte.
pub fn save(src: &Path, dst: &Path, writes: &[RawWrite]) -> Result<(), MetaError> {
    if writes.is_empty() {
        std::fs::copy(src, dst)?;
        return Ok(());
    }
    writes.iter().try_for_each(check_text)?;
    guarded(|| {
        let mut f = XmpFile::new();
        f.open_with(src, XmpOptions::default().for_update())
            .map_err(xmp_err)?;
        let existing = f.get_xmp().cloned();
        let had_xmp = existing.is_some();
        let mut meta = existing.unwrap_or_else(XmpMeta::new);
        for w in writes {
            apply(&mut meta, w)?;
        }
        if !had_xmp && writes.iter().all(|w| w.values.is_none()) {
            // Clearing fields in a file without XMP: nothing to write.
            std::fs::copy(src, dst)?;
            return Ok(());
        }
        f.put_xmp(meta);
        f.save(dst).map_err(xmp_err)
    })
}
