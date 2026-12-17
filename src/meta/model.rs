//! Format-independent metadata model shared by the video and photo backends,
//! the cache, the JSON API and the templates.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The user-editable fields. Everything is normalised on the way in
/// (`Metadata::sanitize`) so every backend only ever sees clean values.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Metadata {
    pub title: Option<String>,
    pub performers: Vec<String>,
    /// `YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or an RFC 3339 date-time.
    pub date: Option<String>,
    /// Lower-case general tags (`femboy`, `gay`, ...). Never contain commas.
    pub tags: Vec<String>,
    pub description: Option<String>,
    /// An `http(s)` URL.
    pub source: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    Title,
    Performers,
    Date,
    Tags,
    Description,
    Source,
}

impl Field {
    pub const ALL: [Field; 6] = [
        Field::Title,
        Field::Performers,
        Field::Date,
        Field::Tags,
        Field::Description,
        Field::Source,
    ];
}

#[derive(Debug, PartialEq, Eq)]
pub struct Invalid {
    pub field: Field,
    pub message: String,
}

impl Metadata {
    /// The title to show in place of the file name: `None` when it is
    /// missing or only whitespace, so callers fall back to the file name.
    pub fn display_title(&self) -> Option<&str> {
        self.title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
    }

    /// Trims, de-duplicates and validates. Reads are never run through this
    /// (we show what is in the file); only edits are.
    pub fn sanitize(mut self) -> Result<Metadata, Invalid> {
        self.title = clean(self.title);
        self.description = clean(self.description);
        self.source = clean(self.source);
        self.date = clean(self.date);

        let mut seen = Vec::<String>::new();
        let mut performers = Vec::new();
        for p in self.performers.drain(..) {
            let p = collapse_ws(&p);
            if !p.is_empty() && !seen.contains(&p.to_lowercase()) {
                seen.push(p.to_lowercase());
                performers.push(p);
            }
        }
        self.performers = performers;

        let mut tags: Vec<String> = Vec::new();
        for t in self.tags.drain(..) {
            for piece in t.split(',') {
                let piece = collapse_ws(piece).to_lowercase();
                if !piece.is_empty() && !tags.contains(&piece) {
                    tags.push(piece);
                }
            }
        }
        self.tags = tags;

        if let Some(d) = &self.date
            && !valid_date(d)
        {
            return Err(Invalid {
                field: Field::Date,
                message: "use YYYY, YYYY-MM, YYYY-MM-DD or an RFC 3339 date-time".into(),
            });
        }
        if let Some(s) = &self.source
            && !valid_url(s)
        {
            return Err(Invalid {
                field: Field::Source,
                message: "must be an http:// or https:// URL".into(),
            });
        }
        Ok(self)
    }
}

fn clean(s: Option<String>) -> Option<String> {
    let s = s?;
    let s = s.replace("\r\n", "\n");
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Hand-rolled so a date check does not need a date crate.
pub fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|d| d.iter().all(u8::is_ascii_digit));
    let num = |r: std::ops::Range<usize>| s.get(r).and_then(|x| x.parse::<u32>().ok());
    if !digits(0..4) {
        return false;
    }
    if b.len() == 4 {
        return true;
    }
    if b.get(4) != Some(&b'-') || !digits(5..7) {
        return false;
    }
    let Some(month) = num(5..7).filter(|m| (1..=12).contains(m)) else {
        return false;
    };
    if b.len() == 7 {
        return true;
    }
    if b.get(7) != Some(&b'-') || !digits(8..10) {
        return false;
    }
    let year = num(0..4).unwrap_or(0);
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !num(8..10).is_some_and(|d| (1..=max).contains(&d)) {
        return false;
    }
    if b.len() == 10 {
        return true;
    }
    // RFC 3339: THH:MM:SS[.frac](Z|±HH:MM)
    let rest = &s[10..];
    let Some(rest) = rest.strip_prefix('T').or_else(|| rest.strip_prefix(' ')) else {
        return false;
    };
    let rb = rest.as_bytes();
    if rb.len() < 9
        || !(rb[2] == b':' && rb[5] == b':')
        || ![0, 1, 3, 4, 6, 7].iter().all(|&i| rb[i].is_ascii_digit())
    {
        return false;
    }
    let hh: u32 = rest[0..2].parse().unwrap_or(99);
    let mm: u32 = rest[3..5].parse().unwrap_or(99);
    let ss: u32 = rest[6..8].parse().unwrap_or(99);
    if hh > 23 || mm > 59 || ss > 60 {
        return false;
    }
    let mut tail = &rest[8..];
    if let Some(frac) = tail.strip_prefix('.') {
        let n = frac.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 {
            return false;
        }
        tail = &frac[n..];
    }
    match tail {
        "Z" | "z" => true,
        t if t.len() == 6 && (t.starts_with('+') || t.starts_with('-')) => {
            t.as_bytes()[3] == b':'
                && t[1..3].parse::<u32>().is_ok_and(|h| h < 24)
                && t[4..6].parse::<u32>().is_ok_and(|m| m < 60)
        }
        _ => false,
    }
}

pub fn valid_url(s: &str) -> bool {
    let Some(rest) = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
    else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty() && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

// ------------------------------------------------------------------ cover

/// A cover image as stored in a file (or staged for storing).
#[derive(Clone, Debug)]
pub struct Cover {
    /// `image/webp`, `image/png` or `image/jpeg`.
    pub mime: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverInfo {
    pub mime: String,
    pub animated: bool,
    pub bytes: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// What an edit does to the cover.
#[derive(Clone, Debug, Default)]
pub enum CoverEdit {
    #[default]
    Keep,
    Remove,
    Set(Cover),
}

// ------------------------------------------------------------------ file info

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    Video,
    Audio,
    Subtitle,
    Other,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamInfo {
    pub kind: Option<StreamKind>,
    pub codec: String,
    pub profile: Option<String>,
    pub language: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
    pub bit_rate: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileInfo {
    /// `MP4`, `Matroska`, `JPEG`, `PNG`, ...
    pub container: String,
    pub size: u64,
    pub duration_secs: Option<f64>,
    /// Overall bit rate in bits per second.
    pub bit_rate: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub streams: Vec<StreamInfo>,
    /// Extra, format-specific facts (camera, colour type, ...), already formatted.
    pub extra: BTreeMap<String, String>,
}

// ------------------------------------------------------------------ snapshot

/// `(mtime, size)` of the file a snapshot was made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Stamp {
    /// Nanoseconds since the Unix epoch (an `i64` is good until the year 2262).
    pub mtime_ns: i64,
    pub size: u64,
}

impl Stamp {
    pub fn of(meta: &std::fs::Metadata) -> Option<Stamp> {
        let mtime = meta.modified().ok()?;
        let ns = match mtime.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_nanos()).ok()?,
            Err(e) => -i64::try_from(e.duration().as_nanos()).ok()?,
        };
        Some(Stamp {
            mtime_ns: ns,
            size: meta.len(),
        })
    }

    /// Opaque token clients echo back to detect concurrent modification.
    pub fn etag(&self) -> String {
        format!("{}-{}", self.mtime_ns, self.size)
    }
}

/// Everything the UI and cache need to know about one file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub metadata: Metadata,
    /// Which raw key supplied each field (e.g. `{"description": "©cmt"}`), so the UI
    /// can say where a fallback value came from.
    pub provenance: BTreeMap<Field, String>,
    pub info: FileInfo,
    pub cover: Option<CoverInfo>,
    /// Name of the canonical location writes go to, per field.
    pub write_targets: BTreeMap<Field, String>,
}
