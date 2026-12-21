//! Glue shared by every photo backend: reading (XMP + read-only fallbacks +
//! facts) and saving (XMP only).

use std::{collections::BTreeMap, fs::File, io::BufReader, path::Path};

use super::{
    super::{
        Loaded, MetaError,
        model::{CoverEdits, Field, FileInfo, valid_date, valid_url},
        normalize::{Raw, RawWrite, Schema},
    },
    exif, jpegscan, pngscan, xmp,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Jpeg,
    Png,
}

impl Kind {
    fn container(self) -> &'static str {
        match self {
            Kind::Jpeg => "JPEG",
            Kind::Png => "PNG",
        }
    }
}

pub fn load(kind: Kind, schema: &'static Schema, path: &Path) -> Result<Loaded, MetaError> {
    let (width, height) = dimensions(path)?;
    let mut raw = Raw::new();
    let mut extra = BTreeMap::new();

    // 1. XMP, the canonical scheme. A broken packet is reported but does not hide
    //    the other tags (`save` refuses to touch such a file).
    let xmp_keys: Vec<&&'static str> = schema.rules.iter().flat_map(|r| r.read.iter()).collect();
    let has_xmp = match xmp::read(path) {
        Ok(Some(meta)) => {
            xmp::to_raw(&meta, xmp_keys, &mut raw);
            true
        }
        Ok(None) => false,
        Err(_) => {
            extra.insert("XMP".into(), "unreadable".into());
            false
        }
    };

    // 2. Read-only fallbacks and facts.
    let ex = exif::read(path);
    // As it shows, which is how its thumbnail is made.
    let (width, height) = if ex.quarter_turn {
        (height, width)
    } else {
        (width, height)
    };
    for (k, v) in ex.raw {
        raw.entry(k).or_insert(v);
    }
    extra.extend(ex.extra);
    let mut dpi = ex.dpi;
    match kind {
        Kind::Jpeg => {
            let s = jpegscan::scan(path)?;
            if let Some(c) = s.comment {
                raw.insert("jpeg:Comment".into(), vec![c]);
            }
            if s.progressive {
                extra.insert("Progressive".into(), "yes".into());
            }
            flag(&mut extra, "ICC profile", s.icc);
            dpi = dpi.or(s.jfif_dpi);
        }
        Kind::Png => {
            let mut s = pngscan::scan(path)?;
            for (k, v) in std::mem::take(&mut s.text) {
                raw.entry(format!("png:{k}")).or_default().push(v);
            }
            extra.insert("Colour type".into(), s.color_name().into());
            extra.insert("Bit depth".into(), s.bit_depth.to_string());
            if s.interlaced {
                extra.insert("Interlaced".into(), "yes".into());
            }
            if s.animated {
                extra.insert("Animated".into(), "yes (APNG)".into());
            }
            flag(&mut extra, "ICC profile", s.icc);
            if !s.icc && s.srgb {
                extra.insert("ICC profile".into(), "sRGB".into());
            }
            dpi = s.dpi().or(dpi);
        }
    }
    flag(&mut extra, "EXIF", ex.present);
    flag(&mut extra, "XMP", has_xmp);
    if let Some((x, y)) = dpi {
        let (x, y) = (x.round(), y.round());
        extra.insert(
            "DPI".into(),
            if x == y {
                format!("{x}")
            } else {
                format!("{x} x {y}")
            },
        );
    }

    drop_unusable(schema, &mut raw);
    Ok(Loaded {
        raw,
        info: FileInfo {
            container: kind.container().into(),
            width: Some(width),
            height: Some(height),
            extra,
            ..FileInfo::default()
        },
        cover: None,
        preview: None,
    })
}

fn flag(extra: &mut BTreeMap<String, String>, label: &str, on: bool) {
    if on {
        extra.insert(label.to_owned(), "yes".to_owned());
    }
}

/// Pixel size from the header only (no decode).
fn dimensions(path: &Path) -> Result<(u32, u32), MetaError> {
    image::ImageReader::new(BufReader::new(File::open(path)?))
        .with_guessed_format()?
        .into_dimensions()
        .map_err(|e| MetaError::Parse(format!("image header: {e}")))
}

pub fn save(
    kind: Kind,
    schema: &'static Schema,
    src: &Path,
    dst: &Path,
    writes: &[RawWrite],
    covers: &CoverEdits,
) -> Result<(), MetaError> {
    if !covers.is_keep() {
        return Err(MetaError::Invalid("photos have no cover art".into()));
    }
    refuse_unclearable(kind, schema, src, writes)?;
    xmp::save(src, dst, writes)
}

/// Clearing a field removes the canonical `dc:*` key and the XMP fallbacks only.
/// If the value would then still be supplied by a read-only EXIF / PNG text key
/// the clear cannot succeed, so say so up front (the generic read-back check
/// would report a confusing "verification failed").
fn refuse_unclearable(
    kind: Kind,
    schema: &'static Schema,
    src: &Path,
    writes: &[RawWrite],
) -> Result<(), MetaError> {
    if writes.iter().all(|w| w.values.is_some()) {
        return Ok(());
    }
    let raw = load(kind, schema, src)?.raw;
    for w in writes.iter().filter(|w| w.values.is_none()) {
        let Some(rule) = schema.rule(w.field) else {
            continue;
        };
        for key in rule.read.iter().skip(1) {
            let removable = xmp::is_xmp_key(key) && w.also_remove.contains(key);
            if !removable && raw.contains_key(*key) {
                return Err(MetaError::Invalid(format!(
                    "cannot clear {:?}: the file also stores it in {key}, which is read-only here (set a new value instead)",
                    w.field
                )));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- read cleanup

/// Date and source values that the edit API would reject are dropped while
/// reading (so the next fallback is tried, and an unrelated edit is never
/// blocked by, say, a PNG `Source` of `Digital Camera`). Dates are normalised
/// first: EXIF `2021:03:04 05:06:07` becomes `2021-03-04T05:06:07`.
fn drop_unusable(schema: &Schema, raw: &mut Raw) {
    for rule in schema.rules {
        for key in rule.read {
            let Some(values) = raw.get_mut(*key) else {
                continue;
            };
            match rule.field {
                Field::Date => {
                    *values = values.iter().filter_map(|v| clean_date(v)).collect();
                }
                Field::Source => values.retain(|v| valid_url(v.trim())),
                _ => {}
            }
        }
    }
    raw.retain(|_, v| !v.is_empty());
}

pub fn clean_date(s: &str) -> Option<String> {
    let s = s.trim().trim_end_matches('\0');
    if valid_date(s) {
        return Some(s.to_owned());
    }
    // EXIF: `YYYY:MM:DD[ HH:MM:SS[+HH:MM]]`
    let mut t = s.to_owned();
    let b = s.as_bytes();
    // Bytes 4 and 7 are ASCII, so only 10 can split a character.
    if b.len() >= 10 && b[4] == b':' && b[7] == b':' && s.is_char_boundary(10) {
        t = format!("{}-{}-{}{}", &s[0..4], &s[5..7], &s[8..10], &s[10..]);
        if t.as_bytes().get(10) == Some(&b' ') {
            t.replace_range(10..11, "T");
        }
    }
    if valid_date(&t) {
        return Some(t);
    }
    // XMP allows `YYYY-MM-DDTHH:MM<zone>`; the app wants seconds.
    let tb = t.as_bytes();
    if tb.len() > 16
        && tb[10] == b'T'
        && tb[13] == b':'
        && tb[14].is_ascii_digit()
        && tb[15].is_ascii_digit()
        && matches!(tb[16], b'Z' | b'z' | b'+' | b'-')
    {
        let mut padded = t.clone();
        padded.insert_str(16, ":00");
        if valid_date(&padded) {
            return Some(padded);
        }
    }
    // A time of day without a zone is not a valid app date (RFC 3339 needs one),
    // and guessing UTC would be wrong: keep the calendar date.
    let day = t.get(..10)?;
    (day.as_bytes()[4] == b'-' && valid_date(day)).then(|| day.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_damaged_exif_date_is_dropped_not_a_panic() {
        // A multi-byte character straddling byte 10 used to panic the slice.
        assert_eq!(clean_date("2021:03:0\u{91}x"), None);
        assert_eq!(
            clean_date("2021:03:04\u{e9}").as_deref(),
            Some("2021-03-04")
        );
    }

    #[test]
    fn dates_are_normalised() {
        assert_eq!(
            clean_date("2021:03:04 05:06:07").as_deref(),
            Some("2021-03-04"),
            "no zone: date only"
        );
        assert_eq!(
            clean_date("2021:03:04 05:06:07+02:00").as_deref(),
            Some("2021-03-04T05:06:07+02:00")
        );
        assert_eq!(
            clean_date("2021-03-04T05:06:07").as_deref(),
            Some("2021-03-04")
        );
        assert_eq!(clean_date("2021:03:04").as_deref(), Some("2021-03-04"));
        assert_eq!(
            clean_date("2021-03-04T05:06+02:00").as_deref(),
            Some("2021-03-04T05:06:00+02:00")
        );
        assert_eq!(clean_date("2021-03").as_deref(), Some("2021-03"));
        assert_eq!(
            clean_date("2021-03-04T05:06:07Z").as_deref(),
            Some("2021-03-04T05:06:07Z")
        );
        assert_eq!(clean_date("0000:00:00 00:00:00"), None);
        assert_eq!(clean_date("Mon, 02 Jan 2006 15:04:05 +0000"), None);
        assert_eq!(clean_date("yesterday"), None);
    }
}
