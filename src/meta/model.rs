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

/// The editor's fields. Their keys (JSON and the form's `data-*`) are the
/// snake_case names; their labels are the messages.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    strum::IntoStaticStr,
    strum::EnumMessage,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum Field {
    #[strum(message = "Title")]
    Title,
    #[strum(message = "Performers")]
    Performers,
    #[strum(message = "Release date")]
    Date,
    #[strum(message = "Tags")]
    Tags,
    #[strum(message = "Description")]
    Description,
    #[strum(message = "Source URL")]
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

/// What an edit does to one cover slot.
#[derive(Clone, Debug, Default)]
pub enum CoverEdit {
    #[default]
    Keep,
    Remove,
    Set(Cover),
}

impl CoverEdit {
    pub fn is_keep(&self) -> bool {
        matches!(self, CoverEdit::Keep)
    }
}

/// The two pictures a video can carry, as stored covers and as
/// thumbnails: a static still (its cover, the poster and grid image; as a
/// thumbnail, a JPEG fitted within `Sizes::still`) and an animated preview
/// (an animated WebP, played on hover). Photos have stills only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Picture {
    Still,
    Animated,
}

/// What an edit does to each cover slot.
#[derive(Clone, Debug, Default)]
pub struct CoverEdits {
    pub still: CoverEdit,
    pub preview: CoverEdit,
}

impl CoverEdits {
    /// Leaves both as they are.
    #[cfg(test)]
    pub const KEEP: CoverEdits = CoverEdits {
        still: CoverEdit::Keep,
        preview: CoverEdit::Keep,
    };

    /// Changes the still only.
    #[cfg(test)]
    pub fn still(edit: CoverEdit) -> Self {
        Self {
            still: edit,
            preview: CoverEdit::Keep,
        }
    }

    /// Changes the preview only.
    #[cfg(test)]
    pub fn preview(edit: CoverEdit) -> Self {
        Self {
            still: CoverEdit::Keep,
            preview: edit,
        }
    }

    pub fn is_keep(&self) -> bool {
        self.still.is_keep() && self.preview.is_keep()
    }
}

/// The pictures a file holds, one per [`Picture`].
#[derive(Clone, Debug, Default)]
pub struct Covers {
    pub still: Option<Cover>,
    pub preview: Option<Cover>,
}

impl Covers {
    pub fn take(self, slot: Picture) -> Option<Cover> {
        match slot {
            Picture::Still => self.still,
            Picture::Animated => self.preview,
        }
    }

    /// Sorts pictures into slots: animated ones are previews, the rest
    /// stills; the first of each kind wins. Older versions stored an animated
    /// preview as the cover, which this reads as the preview.
    pub fn sort(found: impl IntoIterator<Item = Cover>) -> Self {
        let mut out = Self::default();
        for c in found {
            let slot = if c.is_animated() {
                &mut out.preview
            } else {
                &mut out.still
            };
            if slot.is_none() {
                *slot = Some(c);
            }
            if out.still.is_some() && out.preview.is_some() {
                break;
            }
        }
        out
    }

    /// What the file should hold after `edits`.
    pub fn after(self, edits: &CoverEdits) -> Self {
        let apply = |now: Option<Cover>, edit: &CoverEdit| match edit {
            CoverEdit::Keep => now,
            CoverEdit::Remove => None,
            CoverEdit::Set(c) => Some(c.clone()),
        };
        Self {
            still: apply(self.still, &edits.still),
            preview: apply(self.preview, &edits.preview),
        }
    }
}

impl Cover {
    /// An animated WebP: a preview rather than a still.
    pub fn is_animated(&self) -> bool {
        self.mime == "image/webp" && super::cover::webp_is_animated(&self.bytes)
    }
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

impl FileInfo {
    /// Average bits a second: the container's overall rate, else size over
    /// duration. `None` when neither is known (or makes sense).
    pub fn average_bit_rate(&self) -> Option<u64> {
        self.bit_rate.filter(|b| *b > 0).or_else(|| {
            let secs = self.duration_secs.filter(|d| d.is_finite() && *d > 0.0)?;
            let rate = (self.size as f64 * 8.0 / secs).round();
            (rate >= 1.0 && rate < u64::MAX as f64).then_some(rate as u64)
        })
    }
}

#[cfg(test)]
mod bit_rate_tests {
    use super::FileInfo;

    #[test]
    fn the_average_bit_rate_prefers_the_container_then_derives_it() {
        let info = |bit_rate, size, duration_secs| FileInfo {
            bit_rate,
            size,
            duration_secs,
            ..FileInfo::default()
        };
        assert_eq!(
            info(Some(5_000), 1_000, Some(1.0)).average_bit_rate(),
            Some(5_000)
        );
        assert_eq!(info(None, 1_000, Some(2.0)).average_bit_rate(), Some(4_000));
        assert_eq!(
            info(Some(0), 1_000, Some(2.0)).average_bit_rate(),
            Some(4_000)
        );
        assert_eq!(info(None, 1_000, None).average_bit_rate(), None);
        assert_eq!(info(None, 1_000, Some(0.0)).average_bit_rate(), None);
        assert_eq!(info(None, 1_000, Some(f64::NAN)).average_bit_rate(), None);
        assert_eq!(info(None, 0, Some(10.0)).average_bit_rate(), None);
    }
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
        Some(Stamp {
            mtime_ns: crate::clock::unix_ns(mtime),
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
    /// The still ([`Picture::Still`]).
    pub cover: Option<CoverInfo>,
    /// The animated preview ([`Picture::Animated`]), videos only.
    #[serde(default)]
    pub preview: Option<CoverInfo>,
    /// Name of the canonical location writes go to, per field.
    pub write_targets: BTreeMap<Field, String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn sanitize_trims_dedupes_and_splits() {
        let md = Metadata {
            title: Some("  A\r\nTitle \t".into()),
            performers: strings(&["  Ana   Bee ", "ana bee", "ANA BEE", "", "   ", "Cee"]),
            tags: strings(&["Foo, bar ,,", "BAR", " multi   word ", "foo"]),
            description: Some("   ".into()),
            source: Some(" https://example.com/x ".into()),
            date: Some(" 2024-02-29 ".into()),
        }
        .sanitize()
        .unwrap();
        assert_eq!(md.title.as_deref(), Some("A\nTitle"));
        assert_eq!(md.performers, ["Ana Bee", "Cee"], "first spelling wins");
        assert_eq!(md.tags, ["foo", "bar", "multi word"]);
        assert_eq!(md.description, None, "blank is cleared");
        assert_eq!(md.source.as_deref(), Some("https://example.com/x"));
        assert_eq!(md.date.as_deref(), Some("2024-02-29"));
        assert_eq!(md.clone().sanitize().unwrap(), md, "idempotent");
    }

    #[test]
    fn sanitize_names_the_invalid_field() {
        let bad_date = Metadata {
            date: Some("2023-02-29".into()),
            ..Metadata::default()
        };
        assert_eq!(bad_date.sanitize().unwrap_err().field, Field::Date);
        let bad_source = Metadata {
            source: Some("javascript:alert(1)".into()),
            ..Metadata::default()
        };
        assert_eq!(bad_source.sanitize().unwrap_err().field, Field::Source);
        assert_eq!(Metadata::default().sanitize(), Ok(Metadata::default()));
    }

    #[test]
    fn dates() {
        for ok in [
            "2024",
            "0000",
            "2024-01",
            "2024-12",
            "2024-02-29",
            "2000-02-29",
            "2023-04-30",
            "2023-01-31",
            "2024-05-06T07:08:09Z",
            "2024-05-06T07:08:09z",
            "2024-05-06 07:08:09Z",
            "2024-05-06T23:59:60Z",
            "2024-05-06T07:08:09.123456Z",
            "2024-05-06T07:08:09+02:00",
            "2024-05-06T07:08:09-11:30",
        ] {
            assert!(valid_date(ok), "{ok}");
        }
        for bad in [
            "",
            "24",
            "202",
            "20245",
            "2024-",
            "2024-1",
            "2024-00",
            "2024-13",
            "2024-1-01",
            "2024/01/01",
            "2024-01-00",
            "2024-01-32",
            "2023-02-29",
            "1900-02-29",
            "2023-04-31",
            "2024-01-01T",
            "2024-01-01X07:08:09Z",
            "2024-01-01T7:08:09Z",
            "2024-01-01T24:00:00Z",
            "2024-01-01T07:60:00Z",
            "2024-01-01T07:08:61Z",
            "2024-01-01T07:08:09",
            "2024-01-01T07:08:09.Z",
            "2024-01-01T07:08:09+2:00",
            "2024-01-01T07:08:09+24:00",
            "2024-01-01T07:08:09+02:60",
            "2024-01-01T07:08:09+0200",
            "2024-01-01T07:08:09Zjunk",
            "２０２４",
            "2024-01-01T07:08:09+é:00",
        ] {
            assert!(!valid_date(bad), "{bad}");
        }
    }

    #[test]
    fn urls() {
        for ok in [
            "http://a",
            "https://example.com",
            "https://example.com/path?q=1#frag",
            "https://user@example.com:8443/",
            "https://例え.jp/パス",
        ] {
            assert!(valid_url(ok), "{ok}");
        }
        for bad in [
            "",
            "example.com",
            "ftp://example.com",
            "javascript:alert(1)",
            "data:text/html,x",
            "HTTPS://example.com",
            "https://",
            "https:///path",
            "https://?q",
            "https://#x",
            "https://exa mple.com",
            "https://example.com/\n",
            "https://example.com/\u{7}",
            " https://example.com",
        ] {
            assert!(!valid_url(bad), "{bad:?}");
        }
    }

    proptest! {
        #[test]
        fn validators_never_panic(s in "\\PC*") {
            let _ = valid_date(&s);
            let _ = valid_url(&s);
        }

        #[test]
        fn date_validation_never_panics_near_the_format(
            s in "[0-9]{4}(-[0-9]{2}(-[0-9]{2}([T ][0-9:]{0,8}(\\.[0-9]{0,3})?[Zz+\\-é0-9:]{0,7})?)?)?"
        ) {
            let _ = valid_date(&s);
        }

        #[test]
        fn calendar_dates_are_valid_exactly_when_the_day_exists(
            y in 0u32..10000, m in 1u32..=12, d in 1u32..=31
        ) {
            let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
            let days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
            let s = format!("{y:04}-{m:02}-{d:02}");
            prop_assert_eq!(valid_date(&s), d <= days[m as usize - 1], "{}", s);
        }

        #[test]
        fn sanitize_is_idempotent(
            title in proptest::option::of("\\PC{0,20}"),
            performers in proptest::collection::vec("[ a-zA-Z]{0,8}", 0..5),
            tags in proptest::collection::vec("[ ,a-zA-Z]{0,8}", 0..5),
        ) {
            let md = Metadata { title, performers, tags, ..Metadata::default() };
            let once = md.sanitize().unwrap();
            prop_assert!(once.tags.iter().all(|t| !t.contains(',') && t.trim() == t && !t.is_empty()));
            prop_assert_eq!(once.clone().sanitize().unwrap(), once);
        }
    }
}
