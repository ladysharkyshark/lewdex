//! Read-only EXIF fallbacks and camera facts, via `kamadak-exif` (works on the
//! JPEG APP1, the PNG `eXIf` chunk, WebP and AVIF alike).

use std::{collections::BTreeMap, fs::File, io::BufReader, path::Path};

use exif::{Context, In, Tag, Value};

use super::super::normalize::Raw;

const XP_TITLE: Tag = Tag(Context::Tiff, 0x9c9b);
const XP_COMMENT: Tag = Tag(Context::Tiff, 0x9c9c);
const XP_AUTHOR: Tag = Tag(Context::Tiff, 0x9c9d);
const XP_KEYWORDS: Tag = Tag(Context::Tiff, 0x9c9e);

#[derive(Default)]
pub struct ExifRead {
    pub present: bool,
    /// `exif:*` keys for the fallback read priority.
    pub raw: Raw,
    /// Human facts for `FileInfo::extra`.
    pub extra: BTreeMap<String, String>,
    /// Pixels per inch from the EXIF resolution tags.
    pub dpi: Option<(f64, f64)>,
    /// The orientation turns the picture a quarter (5 to 8), so it shows
    /// with width and height swapped.
    pub quarter_turn: bool,
}

/// Never fails: a file without (or with broken) EXIF just yields `present: false`.
pub fn read(path: &Path) -> ExifRead {
    let mut out = ExifRead::default();
    let Ok(file) = File::open(path) else {
        return out;
    };
    let mut reader = exif::Reader::new();
    let exif = match reader
        .continue_on_error(true)
        .read_from_container(&mut BufReader::new(file))
    {
        Ok(e) => e,
        Err(e) => match e.distill_partial_result(|_| {}) {
            Ok(e) => e,
            Err(_) => return out,
        },
    };
    out.present = true;

    let get = |tag: Tag| exif.get_field(tag, In::PRIMARY).map(|f| &f.value);
    let mut put = |key: &str, v: Option<String>| {
        if let Some(v) = v.map(|v| v.trim().trim_end_matches('\0').trim().to_owned())
            && !v.is_empty()
        {
            out.raw.entry(format!("exif:{key}")).or_default().push(v);
        }
    };
    put(
        "ImageDescription",
        get(Tag::ImageDescription).and_then(ascii),
    );
    put("Artist", get(Tag::Artist).and_then(ascii));
    // `OffsetTimeOriginal` (EXIF 2.31) turns the local time into a real instant.
    let offset = get(Tag(Context::Exif, 0x9011))
        .and_then(ascii)
        .map(|s| s.trim().to_owned());
    put(
        "DateTimeOriginal",
        get(Tag::DateTimeOriginal)
            .and_then(ascii)
            .map(|d| format!("{}{}", d.trim(), offset.as_deref().unwrap_or(""))),
    );
    put("XPTitle", get(XP_TITLE).and_then(utf16));
    put("XPComment", get(XP_COMMENT).and_then(utf16));
    // XP* lists are `;`-separated.
    for (key, tag) in [("XPAuthor", XP_AUTHOR), ("XPKeywords", XP_KEYWORDS)] {
        if let Some(s) = get(tag).and_then(utf16) {
            for part in s.split(';') {
                put(key, Some(part.to_owned()));
            }
        }
    }

    let shown = |tag: Tag| {
        exif.get_field(tag, In::PRIMARY)
            .map(|f| f.display_value().with_unit(&exif).to_string())
            .map(|s| s.trim().trim_matches('"').to_owned())
            .filter(|s| !s.is_empty())
    };
    let make = shown(Tag::Make);
    let model = shown(Tag::Model);
    let camera = match (make, model) {
        (Some(a), Some(b)) if b.to_lowercase().starts_with(&a.to_lowercase()) => Some(b),
        (Some(a), Some(b)) => Some(format!("{a} {b}")),
        (a, b) => a.or(b),
    };
    let mut fact = |label: &str, v: Option<String>| {
        if let Some(v) = v {
            out.extra.insert(label.to_owned(), v);
        }
    };
    fact("Camera", camera);
    fact("Lens", shown(Tag::LensModel));
    fact(
        "Exposure",
        shown(Tag::ExposureTime).map(|s| format!("{s} s")),
    );
    fact("Aperture", shown(Tag::FNumber));
    fact("ISO", shown(Tag::PhotographicSensitivity));
    fact("Focal length", shown(Tag::FocalLength));
    let turn = get(Tag::Orientation).and_then(|v| v.get_uint(0));
    out.quarter_turn = matches!(turn, Some(5..=8));
    fact("Orientation", turn.map(orientation));

    let unit_inch = !matches!(
        get(Tag::ResolutionUnit).and_then(|v| v.get_uint(0)),
        Some(3)
    );
    let res = |tag: Tag| match get(tag)? {
        Value::Rational(r) => r.first().filter(|r| r.denom != 0).map(|r| r.to_f64()),
        _ => None,
    };
    if let (Some(x), Some(y)) = (res(Tag::XResolution), res(Tag::YResolution)) {
        let k = if unit_inch { 1.0 } else { 2.54 };
        out.dpi = Some((x * k, y * k));
    }
    out
}

fn orientation(n: u32) -> String {
    match n {
        1 => "normal",
        2 => "mirrored",
        3 => "rotated 180\u{b0}",
        4 => "flipped vertically",
        5 => "transposed",
        6 => "rotated 90\u{b0} clockwise",
        7 => "transversed",
        8 => "rotated 90\u{b0} counter-clockwise",
        _ => return format!("unknown ({n})"),
    }
    .to_owned()
}

/// EXIF ASCII is nominally 7-bit; real files hold UTF-8 or Latin-1.
fn ascii(v: &Value) -> Option<String> {
    let Value::Ascii(parts) = v else { return None };
    let bytes = parts.first()?;
    Some(match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    })
}

/// Windows `XP*` tags: UTF-16LE bytes.
fn utf16(v: &Value) -> Option<String> {
    let Value::Byte(bytes) = v else { return None };
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    Some(String::from_utf16_lossy(&units[..end]))
}
