//! Matroska (`.mkv`) backend.
//!
//! Reading walks the element headers only (Cluster bodies are skipped, so a
//! multi-GB file costs a handful of small reads); tags, attachments and tracks
//! are parsed with the `tagpatch` crate's EBML layer. Writing never
//! touches the source: `save` asks `tagpatch::mkv::plan` for the edited file, in
//! which every Cluster is copied byte-for-byte and only SeekHead, Tags,
//! Attachments and Cues are rebuilt, and the stager executes that plan.
//!
//! Keys are Matroska tag names, upper-cased. Read priority / canonical write key
//! (the first key is the one written):
//!
//! | field       | keys                                             |
//! |-------------|--------------------------------------------------|
//! | title       | `TITLE`, `SEGMENT_TITLE` (Segment Info's Title)  |
//! | performers  | `ACTOR`, `ARTIST`, `LEAD_PERFORMER`              |
//! | date        | `DATE_RELEASED`, `DATE_RECORDED`                 |
//! | tags        | `KEYWORDS` (one comma separated SimpleTag), `GENRE` |
//! | description | `DESCRIPTION`, `SUMMARY`, `SYNOPSIS`, `COMMENT`  |
//! | source      | `URL`                                            |
//!
//! Reads come from every *global* Tag (no Track/Edition/Chapter/Attachment UID);
//! for each key the level-50 tag wins. Writes go to the global level-50 tag
//! (created when missing). Clearing a field removes its keys from every global
//! tag (and the Segment Info title for `SEGMENT_TITLE`), otherwise a lower
//! priority copy would shine through and the field could never be emptied.
//!
//! Covers: the still is attachment `cover.webp`, else `cover.jpg`/`cover.jpeg`/
//! `cover.png`, else any `cover.*` image; the animated preview is
//! `preview.webp`. Pictures are sorted by what they are (see
//! [`Covers::sort`]): an animated `cover.webp`, as older versions wrote, is
//! the preview. Changing either rewrites both: every `cover.*` and
//! `preview.*` attachment is replaced by `cover.<ext>` and `preview.webp`,
//! first in the list.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use crate::meta::{
    Format, Loaded, MetaError,
    cover::{info_of, sniff_mime},
    model::{Cover, CoverEdits, CoverInfo, Covers, Field, FileInfo, StreamInfo, StreamKind},
    normalize::{Codec, Raw, RawWrite, Rule, Schema},
    stage::Stager,
};
use tagpatch::mkv::{
    self as tp, AttFile, Attachments, Elem, NewAttachment, TagsRead,
    ebml::{self, id},
};

type Res<T> = Result<T, MetaError>;

pub struct Mkv;

pub static SCHEMA: Schema = Schema {
    name: "mkv",
    rules: &[
        Rule {
            field: Field::Title,
            read: &["TITLE", "SEGMENT_TITLE"],
            codec: Codec::Text,
        },
        Rule {
            field: Field::Performers,
            read: &["ACTOR", "ARTIST", "LEAD_PERFORMER"],
            codec: Codec::List,
        },
        Rule {
            field: Field::Date,
            read: &["DATE_RELEASED", "DATE_RECORDED"],
            codec: Codec::Text,
        },
        Rule {
            field: Field::Tags,
            read: &["KEYWORDS", "GENRE"],
            codec: Codec::CommaList,
        },
        Rule {
            field: Field::Description,
            read: &["DESCRIPTION", "SUMMARY", "SYNOPSIS", "COMMENT"],
            codec: Codec::Text,
        },
        Rule {
            field: Field::Source,
            read: &["URL"],
            codec: Codec::Text,
        },
    ],
};

/// Tags and Info are read fully into memory; refuse anything absurd.
const MEM_LIMIT: u64 = 256 << 20;

struct Opened {
    rd: BufReader<File>,
    lay: ebml::Layout,
}

fn open(path: &Path) -> Res<Opened> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut rd = BufReader::new(file);
    let lay = tp::scan_file(&mut rd, len)?;
    Ok(Opened { rd, lay })
}

fn first(lay: &ebml::Layout, want: u32) -> Option<Elem> {
    lay.children.iter().find(|e| e.id == want).copied()
}

/// The still and preview attachments of the file.
fn find_covers(o: &mut Opened) -> Covers {
    let Some(e) = first(&o.lay, id::ATTACHMENTS) else {
        return Covers::default();
    };
    let Ok(atts) = tp::read_attachments(&mut o.rd, e) else {
        return Covers::default();
    };
    let rd = &mut o.rd;
    Covers::sort(
        candidates(&atts)
            .into_iter()
            .filter_map(|f| read_cover(rd, f).ok().flatten()),
    )
}

fn info(c: Option<&Cover>) -> Option<CoverInfo> {
    c.and_then(|c| info_of(&c.bytes))
}

impl Format for Mkv {
    fn schema(&self) -> &'static Schema {
        &SCHEMA
    }

    fn supports_cover(&self) -> bool {
        true
    }

    fn load(&self, path: &Path) -> Result<Loaded, MetaError> {
        let mut o = open(path)?;
        let size = std::fs::metadata(path)?.len();

        let mut tags = TagsRead::default();
        for e in o.lay.children.iter().filter(|e| e.id == id::TAGS) {
            let body = ebml::read_body(&mut o.rd, e, MEM_LIMIT)?;
            tags.add_tags_body(&body);
        }
        let track_bps = tags.track_bps.clone();
        let mut raw: Raw = tags.into_values();

        let info_body = match first(&o.lay, id::INFO) {
            Some(e) => Some(ebml::read_body(&mut o.rd, &e, MEM_LIMIT)?),
            None => None,
        };
        let seg = info_body
            .as_deref()
            .map(parse_segment_info)
            .unwrap_or_default();
        if let Some(t) = seg.title.filter(|t| !t.trim().is_empty()) {
            raw.entry("SEGMENT_TITLE".to_owned()).or_default().push(t);
        }

        let mut info = FileInfo {
            container: "Matroska".into(),
            size,
            ..FileInfo::default()
        };
        info.duration_secs = seg.duration_secs;
        info.bit_rate = seg
            .duration_secs
            .filter(|d| *d > 0.0)
            .map(|d| (size as f64 * 8.0 / d).round() as u64);
        if let Some(e) = first(&o.lay, id::TRACKS) {
            let body = ebml::read_body(&mut o.rd, &e, MEM_LIMIT)?;
            info.streams = parse_tracks(&body, &track_bps);
            if let Some(v) = info
                .streams
                .iter()
                .find(|s| s.kind == Some(StreamKind::Video))
            {
                (info.width, info.height) = (v.width, v.height);
            }
        }

        let covers = find_covers(&mut o);
        Ok(Loaded {
            raw,
            info,
            cover: self::info(covers.still.as_ref()),
            preview: self::info(covers.preview.as_ref()),
        })
    }

    fn covers(&self, path: &Path) -> Result<Covers, MetaError> {
        Ok(find_covers(&mut open(path)?))
    }

    fn save(
        &self,
        src: &Path,
        dst: &Path,
        writes: &[RawWrite],
        covers: &CoverEdits,
        stage: &Stager,
    ) -> Result<(), MetaError> {
        let after = if covers.is_keep() {
            None
        } else {
            Some(self.covers(src)?.after(covers))
        };
        let edit = edit_for(writes, after.as_ref())?;
        let mut source = File::open(src)?;
        let plan = tp::plan(&mut source, &edit, &tp::Options::default())?;
        stage.execute(&plan, &mut source, src, dst)
    }
}

/// The `tagpatch` edit for planned writes and, if they change, the pictures
/// the file should hold.
fn edit_for(writes: &[RawWrite], covers: Option<&Covers>) -> Res<tp::Edit> {
    let mut edit = tp::Edit::new();
    let clear = |edit: &mut tp::Edit, key: &str| {
        // `SEGMENT_TITLE` is the Segment Info title, not a SimpleTag; removing a
        // SimpleTag of that name too is harmless and keeps the field clearable.
        if key == "SEGMENT_TITLE" {
            edit.clear_segment_title();
        }
        edit.tags.clear(key);
    };
    for w in writes {
        match &w.values {
            Some(values) if !values.is_empty() => {
                edit.tags.set(w.key, values.iter().cloned());
            }
            _ => {
                clear(&mut edit, w.key);
                for k in w.also_remove {
                    clear(&mut edit, k);
                }
            }
        }
    }
    if let Some(covers) = covers {
        edit.remove_attachments(|f| is_cover_name(&f.name) || is_preview_name(&f.name));
        if let Some(c) = &covers.still {
            edit.add_attachment(cover_attachment(c, "cover", "Cover")?);
        }
        if let Some(c) = &covers.preview {
            edit.add_attachment(cover_attachment(c, "preview", "Animated preview")?);
        }
    }
    Ok(edit)
}

// ------------------------------------------------------------------ cover

/// Any attachment named `cover.<something>` is "the cover" for editing purposes.
fn is_cover_name(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("cover.")
}

/// `preview.<something>`: the animated preview.
fn is_preview_name(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("preview.")
}

/// The attachments that may hold a picture, best first: `preview.webp`,
/// `cover.webp`, then `cover.jpg/.jpeg/.png`, then any other `cover.*`
/// image, in file order within a tier. Which is the still and which the
/// preview is up to their contents.
fn candidates(a: &Attachments) -> Vec<&AttFile> {
    let files: Vec<&AttFile> = a.files.iter().flatten().collect();
    let lower = |f: &AttFile| f.name.to_ascii_lowercase();
    let tiers: [&dyn Fn(&AttFile) -> bool; 4] = [
        &|f| lower(f) == "preview.webp",
        &|f| lower(f) == "cover.webp",
        &|f| matches!(lower(f).as_str(), "cover.jpg" | "cover.jpeg" | "cover.png"),
        &|f| is_cover_name(&f.name) && f.mime.to_ascii_lowercase().starts_with("image/"),
    ];
    let mut out: Vec<&AttFile> = Vec::new();
    for t in tiers {
        for f in files.iter().copied().filter(|f| t(f)) {
            if !out.iter().any(|o| std::ptr::eq(*o, f)) {
                out.push(f);
            }
        }
    }
    out
}

/// Largest cover read from a file.
const MAX_COVER: u64 = 1 << 31;

/// The cover bytes (`FileData` of the chosen attachment).
fn read_cover<R: std::io::Read + std::io::Seek>(r: &mut R, f: &AttFile) -> Res<Option<Cover>> {
    let Some(bytes) = tp::read_file_data(r, f, MAX_COVER)? else {
        return Ok(None);
    };
    let mime = sniff_mime(&bytes).map(str::to_owned).or_else(|| {
        f.mime
            .to_ascii_lowercase()
            .starts_with("image/")
            .then(|| f.mime.clone())
    });
    Ok(mime.map(|mime| Cover { mime, bytes }))
}

/// A picture as an attachment named `<stem>.<ext>` (`cover.<ext>` is
/// first-class per the Matroska attachment guidelines).
fn cover_attachment(cover: &Cover, stem: &str, description: &str) -> Res<NewAttachment> {
    let ext = match cover.mime.as_str() {
        "image/webp" => "webp",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        other => return Err(MetaError::Invalid(format!("cannot store a {other} cover"))),
    };
    Ok(NewAttachment {
        name: format!("{stem}.{ext}"),
        media_type: cover.mime.clone(),
        description: Some(description.to_owned()),
        data: cover.bytes.clone(),
    })
}

// ------------------------------------------------------------------ info

#[derive(Default)]
struct SegmentInfo {
    title: Option<String>,
    duration_secs: Option<f64>,
}

fn parse_segment_info(body: &[u8]) -> SegmentInfo {
    let (_, body) = ebml::strip_crc(body);
    let mut scale = 1_000_000u64;
    let mut duration = None;
    let mut title = None;
    for e in ebml::scan_slice(body).unwrap_or_default() {
        let Ok(b) = ebml::body_of(body, &e) else {
            continue;
        };
        match e.id {
            id::TIMESTAMP_SCALE => scale = ebml::read_uint(b).max(1),
            id::DURATION => duration = ebml::read_float(b),
            id::TITLE => title = Some(ebml::read_text(b)),
            _ => {}
        }
    }
    SegmentInfo {
        title,
        duration_secs: duration
            .filter(|d| d.is_finite() && *d >= 0.0)
            .map(|d| d * scale as f64 / 1e9),
    }
}

fn parse_tracks(body: &[u8], bps: &std::collections::HashMap<u64, u64>) -> Vec<StreamInfo> {
    let (_, body) = ebml::strip_crc(body);
    let mut out = Vec::new();
    for e in ebml::scan_slice(body).unwrap_or_default() {
        if e.id != id::TRACK_ENTRY {
            continue;
        }
        // An entry we cannot decode is skipped rather than failing the whole load.
        let Some(t) = ebml::body_of(body, &e).ok().and_then(track_entry) else {
            continue;
        };
        let kind = match t.track_type {
            1 => StreamKind::Video,
            2 => StreamKind::Audio,
            17 => StreamKind::Subtitle,
            _ => StreamKind::Other,
        };
        let lang = t.language;
        let mut s = StreamInfo {
            kind: Some(kind),
            codec: codec_name(&t.codec_id),
            language: (!lang.is_empty() && lang != "und").then_some(lang),
            fps: t
                .default_duration
                .filter(|d| *d > 0 && kind == StreamKind::Video)
                .map(|d| (1e9 / d as f64 * 1000.0).round() / 1000.0),
            bit_rate: t.uid.and_then(|uid| bps.get(&uid)).copied(),
            width: t.width.and_then(|w| u32::try_from(w).ok()),
            height: t.height.and_then(|h| u32::try_from(h).ok()),
            ..StreamInfo::default()
        };
        if kind == StreamKind::Audio {
            s.channels = u32::try_from(t.channels).ok();
            s.sample_rate = Some(t.sampling_frequency.round() as u32).filter(|r| *r > 0);
        }
        out.push(s);
    }
    out
}

/// What we read of a `TrackEntry`, with the specification's defaults.
struct Track {
    track_type: u64,
    uid: Option<u64>,
    codec_id: String,
    /// `LanguageBCP47` when present, else `Language` (default `eng`).
    language: String,
    default_duration: Option<u64>,
    width: Option<u64>,
    height: Option<u64>,
    channels: u64,
    sampling_frequency: f64,
}

/// TrackEntry children (RFC 9559, section 5.1.4.1).
mod track_id {
    pub const TRACK_TYPE: u32 = 0x83;
    pub const TRACK_UID: u32 = 0x73C5;
    pub const CODEC_ID: u32 = 0x86;
    pub const LANGUAGE: u32 = 0x22_B59C;
    pub const LANGUAGE_BCP47: u32 = 0x22_B59D;
    pub const DEFAULT_DURATION: u32 = 0x23_E383;
    pub const VIDEO: u32 = 0xE0;
    pub const PIXEL_WIDTH: u32 = 0xB0;
    pub const PIXEL_HEIGHT: u32 = 0xBA;
    pub const AUDIO: u32 = 0xE1;
    pub const SAMPLING_FREQUENCY: u32 = 0xB5;
    pub const CHANNELS: u32 = 0x9F;
}

/// A `TrackEntry` body; `None` without the mandatory TrackType or CodecID.
fn track_entry(body: &[u8]) -> Option<Track> {
    use track_id::*;
    let mut t = Track {
        track_type: 0,
        uid: None,
        codec_id: String::new(),
        language: "eng".into(),
        default_duration: None,
        width: None,
        height: None,
        channels: 1,
        sampling_frequency: 8000.0,
    };
    let (mut track_type, mut codec_id, mut bcp47) = (None, None, None);
    let (_, body) = ebml::strip_crc(body);
    for e in ebml::scan_slice(body).ok()? {
        let b = ebml::body_of(body, &e).ok()?;
        match e.id {
            TRACK_TYPE => track_type = Some(ebml::read_uint(b)),
            TRACK_UID => t.uid = Some(ebml::read_uint(b)),
            CODEC_ID => codec_id = Some(ebml::read_text(b)),
            LANGUAGE => t.language = ebml::read_text(b),
            LANGUAGE_BCP47 => bcp47 = Some(ebml::read_text(b)).filter(|l| !l.is_empty()),
            DEFAULT_DURATION => t.default_duration = Some(ebml::read_uint(b)),
            VIDEO | AUDIO => {
                let (_, b) = ebml::strip_crc(b);
                for c in ebml::scan_slice(b).ok()? {
                    let v = ebml::body_of(b, &c).ok()?;
                    match c.id {
                        PIXEL_WIDTH => t.width = Some(ebml::read_uint(v)),
                        PIXEL_HEIGHT => t.height = Some(ebml::read_uint(v)),
                        CHANNELS => t.channels = ebml::read_uint(v),
                        SAMPLING_FREQUENCY => {
                            t.sampling_frequency = ebml::read_float(v).unwrap_or(0.0)
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    t.track_type = track_type?;
    t.codec_id = codec_id?;
    if let Some(l) = bcp47 {
        t.language = l;
    }
    Some(t)
}

fn codec_name(codec_id: &str) -> String {
    let known = match codec_id {
        "V_MPEG4/ISO/AVC" => "H.264",
        "V_MPEGH/ISO/HEVC" => "H.265",
        "V_AV1" => "AV1",
        "V_VP9" => "VP9",
        "V_VP8" => "VP8",
        "V_MPEG4/ISO/ASP" => "MPEG-4 ASP",
        "V_MPEG2" => "MPEG-2",
        "V_MPEG1" => "MPEG-1",
        "A_OPUS" => "Opus",
        "A_FLAC" => "FLAC",
        "A_AC3" => "AC-3",
        "A_EAC3" => "E-AC-3",
        "A_VORBIS" => "Vorbis",
        "A_MPEG/L3" => "MP3",
        "A_MPEG/L2" => "MP2",
        "A_TRUEHD" => "TrueHD",
        "S_TEXT/UTF8" => "SubRip",
        "S_TEXT/ASS" | "S_ASS" => "ASS",
        "S_TEXT/SSA" | "S_SSA" => "SSA",
        "S_TEXT/WEBVTT" => "WebVTT",
        "S_HDMV/PGS" => "PGS",
        "S_VOBSUB" => "VobSub",
        _ if codec_id.starts_with("A_AAC") => "AAC",
        _ if codec_id.starts_with("A_DTS") => "DTS",
        _ if codec_id.starts_with("A_PCM") => "PCM",
        _ => return codec_id.to_owned(),
    };
    known.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::MetaError;
    use crate::meta::model::{CoverEdit, CoverSlot};
    use crate::testutil::{decodes_cleanly, ffmpeg, ffmpeg_stdout, ffprobe, have_ffmpeg, scratch};
    use std::path::PathBuf;
    use tempfile::TempDir;

    use crate::meta::{
        model::{Field, Metadata},
        normalize, read_snapshot, write_edited,
    };

    // ------------------------------------------------------------ helpers

    /// `None` (test is skipped) when ffmpeg / ffprobe are not installed.
    fn tools() -> Option<()> {
        have_ffmpeg().then_some(())
    }

    /// Synthetic 6 s file: H.264 + AAC, global tags, a track tag, 3 chapters, a
    /// font-ish attachment and a `cover.png` attachment.
    fn make_source(dir: &TempDir, extra: &[&str]) -> PathBuf {
        std::fs::write(
            dir.path().join("fake.ttf"),
            (0..3000u32)
                .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
                .collect::<Vec<u8>>(),
        )
        .unwrap();
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=16x16",
            "-frames:v",
            "1",
            dir.path().join("cover.png").to_str().unwrap(),
        ]);
        std::fs::write(
            dir.path().join("meta.txt"),
            ";FFMETADATA1\ntitle=Old Title\nartist=Old Artist\ncomment=old comment\nCUSTOM_THING=hello\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=2000\ntitle=One\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=2000\nEND=4000\ntitle=Two\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=4000\nEND=6000\ntitle=Three\n",
        )
        .unwrap();
        let out = dir.path().join("src.mkv");
        let mut args = vec![
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=6:size=320x240:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=6",
            "-i",
            dir.path()
                .join("meta.txt")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map_metadata",
            "2",
            "-map_chapters",
            "2",
            "-c:v",
            "libx264",
            "-g",
            "25",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-metadata:s:a:0",
            "title=Audio track",
            "-metadata:s:a:0",
            "language=eng",
            "-attach",
            dir.path()
                .join("fake.ttf")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
            "-metadata:s:t:0",
            "mimetype=font/ttf",
            "-attach",
            dir.path()
                .join("cover.png")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
            "-metadata:s:t:1",
            "mimetype=image/png",
        ];
        args.extend_from_slice(extra);
        args.push(out.to_str().unwrap().to_owned().leak());
        ffmpeg(&args);
        out
    }

    fn webp(w: u32, h: u32) -> Cover {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            w,
            h,
            image::Rgb([20, 200, 90]),
        ));
        Cover {
            mime: "image/webp".into(),
            bytes: crate::meta::cover::encode_webp(&img).unwrap(),
        }
    }

    fn wanted() -> Metadata {
        Metadata {
            title: Some("New Title".into()),
            performers: vec!["Ann Example".into(), "Bo Example".into()],
            date: Some("2024-05-06".into()),
            tags: vec!["femboy".into(), "gay".into()],
            description: Some("Line one\nline two".into()),
            source: Some("https://example.com/video/1".into()),
        }
    }

    fn frame_md5(path: &Path, map: &str) -> String {
        let out = ffmpeg_stdout(&[
            "-i",
            path.to_str().unwrap(),
            "-map",
            map,
            "-f",
            "framemd5",
            "-",
        ]);
        let lines: Vec<&str> = out.lines().filter(|l| !l.starts_with('#')).collect();
        assert!(lines.len() > 50, "suspiciously few frames");
        lines.join("\n")
    }

    fn assert_decodes_and_seeks(path: &Path) {
        assert!(decodes_cleanly(path), "decode errors in {}", path.display());
        let p = path.to_str().unwrap();
        ffmpeg(&["-ss", "4", "-i", p, "-frames:v", "1", "-f", "null", "-"]);
    }

    fn probe(path: &Path, what: &[&str]) -> serde_json::Value {
        let mut args = vec!["-of", "json"];
        args.extend_from_slice(what);
        args.push(path.to_str().unwrap());
        serde_json::from_str(&ffprobe(&args)).unwrap()
    }

    fn attachment_names(path: &Path) -> Vec<String> {
        let v = probe(path, &["-show_streams"]);
        v["streams"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["codec_type"] == "attachment")
            .map(|s| s["tags"]["filename"].as_str().unwrap_or("").to_owned())
            .collect()
    }

    /// Independent structural validation: SeekHead and Cues point at the right
    /// elements, every CRC-32 is valid, the Segment size matches the file.
    fn check_structure(path: &Path) {
        let mut o = open(path).unwrap();
        let lay = &o.lay;
        assert!(lay.damaged.is_none(), "{:?}", lay.damaged);
        let at = |abs: u64| lay.children.iter().find(|e| e.start == abs);
        let mut clusters = 0;
        let mut cue_points = 0;
        let mut crcs = 0;
        for e in lay.children.clone() {
            let body = if e.size < (64 << 20) {
                Some(ebml::read_body(&mut o.rd, &e, 64 << 20).unwrap())
            } else {
                None
            };
            if let Some(b) = &body
                && b.len() >= 6
                && b[0] == 0xBF
                && b[1] == 0x84
                && e.id != id::CLUSTER
            {
                let mut c = ebml::Crc::new();
                c.update(&b[6..]);
                assert_eq!(
                    c.finish().to_le_bytes(),
                    b[2..6],
                    "bad CRC in element 0x{:X}",
                    e.id
                );
                crcs += 1;
            }
            match e.id {
                id::CLUSTER => clusters += 1,
                id::SEEKHEAD => {
                    let b = body.unwrap();
                    for s in ebml::scan_slice(&b)
                        .unwrap()
                        .iter()
                        .filter(|s| s.id == id::SEEK)
                    {
                        let sb = ebml::body_of(&b, s).unwrap();
                        let sid =
                            ebml::read_uint(ebml::find_child(sb, id::SEEK_ID).unwrap()) as u32;
                        let pos = ebml::read_uint(ebml::find_child(sb, id::SEEK_POSITION).unwrap());
                        let target = at(lay.data_start + pos).unwrap_or_else(|| {
                            panic!("SeekHead entry {sid:X} -> {pos} hits no element")
                        });
                        assert_eq!(target.id, sid, "SeekHead entry points at the wrong element");
                    }
                }
                id::CUES => {
                    let b = body.unwrap();
                    let (_, inner) = ebml::strip_crc(&b);
                    for cp in ebml::scan_slice(inner)
                        .unwrap()
                        .iter()
                        .filter(|c| c.id == id::CUE_POINT)
                    {
                        let cpb = ebml::body_of(inner, cp).unwrap();
                        for tp in ebml::scan_slice(cpb)
                            .unwrap()
                            .iter()
                            .filter(|c| c.id == id::CUE_TRACK_POSITIONS)
                        {
                            let pos = ebml::read_uint(
                                ebml::find_child(
                                    ebml::body_of(cpb, tp).unwrap(),
                                    id::CUE_CLUSTER_POSITION,
                                )
                                .unwrap(),
                            );
                            let t = at(lay.data_start + pos).expect("cue points at no element");
                            assert_eq!(t.id, id::CLUSTER, "cue points at a non-cluster");
                            cue_points += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        let has_cues = lay.children.iter().any(|e| e.id == id::CUES);
        assert!(
            clusters > 0 && (cue_points > 0 || !has_cues),
            "{clusters} clusters, {cue_points} cues"
        );
        let _ = crcs;
        assert_eq!(lay.data_end, lay.file_len);
    }

    fn global_tags(path: &Path) -> serde_json::Value {
        probe(path, &["-show_entries", "format_tags:stream_tags"])
    }

    // ------------------------------------------------------------ tests

    #[test]
    fn schema_is_consistent_and_canonical_keys_are_first() {
        SCHEMA.check().unwrap();
        assert_eq!(SCHEMA.canonical(Field::Title), Some("TITLE"));
        assert_eq!(SCHEMA.canonical(Field::Tags), Some("KEYWORDS"));
        assert_eq!(SCHEMA.canonical(Field::Source), Some("URL"));
    }

    #[test]
    fn reads_the_source_file() {
        let Some(()) = tools() else { return };
        let d = scratch();
        let src = make_source(&d, &[]);
        let snap = read_snapshot(&src).unwrap();
        assert_eq!(snap.metadata.title.as_deref(), Some("Old Title"));
        assert_eq!(snap.provenance[&Field::Title], "SEGMENT_TITLE");
        assert_eq!(snap.metadata.performers, ["Old Artist"]);
        assert_eq!(snap.provenance[&Field::Performers], "ARTIST");
        assert_eq!(snap.metadata.description.as_deref(), Some("old comment"));
        assert_eq!(snap.provenance[&Field::Description], "COMMENT");
        let c = snap.cover.expect("cover.png is the cover");
        assert_eq!(
            (c.mime.as_str(), c.width, c.height),
            ("image/png", Some(16), Some(16))
        );
        let i = &snap.info;
        assert_eq!(
            (i.container.as_str(), i.width, i.height),
            ("Matroska", Some(320), Some(240))
        );
        assert!(
            (i.duration_secs.unwrap() - 6.0).abs() < 0.2,
            "{:?}",
            i.duration_secs
        );
        assert!(i.bit_rate.unwrap() > 0 && i.size > 0);
        assert_eq!(i.streams.len(), 2);
        assert_eq!(
            (i.streams[0].codec.as_str(), i.streams[0].kind),
            ("H.264", Some(StreamKind::Video))
        );
        assert_eq!(i.streams[0].fps, Some(25.0));
        let a = &i.streams[1];
        assert_eq!(
            (a.codec.as_str(), a.kind, a.channels),
            ("AAC", Some(StreamKind::Audio), Some(1))
        );
        assert_eq!(
            (a.language.as_deref(), a.sample_rate),
            (Some("eng"), Some(44100))
        );
        check_structure(&src);
    }

    #[test]
    fn full_edit_keeps_everything_else_and_is_idempotent() {
        let Some(()) = tools() else { return };
        let d = scratch();
        let src = make_source(&d, &[]);
        let before = std::fs::read(&src).unwrap();
        let (v0, a0) = (frame_md5(&src, "0:v:0"), frame_md5(&src, "0:a:0"));
        let chapters0 = probe(&src, &["-show_chapters"]);

        let out = d.path().join("out.mkv");
        let cover = webp(32, 24);
        write_edited(
            &src,
            &out,
            &wanted(),
            &CoverEdits::still(CoverEdit::Set(cover.clone())),
            &crate::meta::stage::Stager::new(),
        )
        .unwrap();

        // (8) the source is untouched
        assert_eq!(std::fs::read(&src).unwrap(), before);

        // (1) reads back exactly what was written, from the canonical keys
        let snap = read_snapshot(&out).unwrap();
        assert_eq!(snap.metadata, wanted());
        let p = &snap.provenance;
        assert_eq!(p[&Field::Title], "TITLE");
        assert_eq!(p[&Field::Performers], "ACTOR");
        assert_eq!(p[&Field::Date], "DATE_RELEASED");
        assert_eq!(p[&Field::Tags], "KEYWORDS");
        assert_eq!(p[&Field::Description], "DESCRIPTION");
        assert_eq!(p[&Field::Source], "URL");
        let ci = snap.cover.unwrap();
        assert_eq!(
            (ci.mime.as_str(), ci.width, ci.height, ci.bytes),
            ("image/webp", Some(32), Some(24), cover.bytes.len() as u64)
        );
        let got = Mkv.cover(&out, CoverSlot::Still).unwrap().unwrap();
        assert_eq!((got.mime.as_str(), got.bytes), ("image/webp", cover.bytes));

        // (2) (3) (5) decodes, same frames, seeks, structure is valid
        assert_decodes_and_seeks(&out);
        assert_eq!(frame_md5(&out, "0:v:0"), v0);
        assert_eq!(frame_md5(&out, "0:a:0"), a0);
        check_structure(&out);

        // (4) nothing else was lost
        assert_eq!(probe(&out, &["-show_chapters"]), chapters0);
        let tags = global_tags(&out);
        assert_eq!(tags["format"]["tags"]["CUSTOM_THING"], "hello");
        assert_eq!(
            tags["format"]["tags"]["ARTIST"], "Old Artist",
            "shadowed, not deleted"
        );
        assert_eq!(tags["format"]["tags"]["COMMENT"], "old comment");
        assert_eq!(tags["streams"][1]["tags"]["title"], "Audio track");
        let names = attachment_names(&out);
        assert_eq!(
            names,
            ["cover.webp", "fake.ttf"],
            "cover first, cover.png replaced, font kept"
        );
        let font = probe(&out, &["-show_streams"]);
        assert!(
            font["streams"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["tags"]["mimetype"] == "font/ttf")
        );
        let info = &snap.info;
        assert_eq!(info.streams.len(), 2);

        // (6) a second edit works; a no-op edit changes nothing at all
        let again = d.path().join("again.mkv");
        let mut w2 = wanted();
        w2.title = Some("Second Title".into());
        w2.performers = vec!["Cy".into()];
        w2.tags = vec!["one".into()];
        write_edited(
            &out,
            &again,
            &w2,
            &CoverEdits::KEEP,
            &crate::meta::stage::Stager::new(),
        )
        .unwrap();
        assert_eq!(read_snapshot(&again).unwrap().metadata, w2);
        assert_eq!(
            Mkv.cover(&again, CoverSlot::Still).unwrap().unwrap().bytes,
            Mkv.cover(&out, CoverSlot::Still).unwrap().unwrap().bytes
        );
        assert_decodes_and_seeks(&again);
        check_structure(&again);
        assert_eq!(frame_md5(&again, "0:v:0"), v0);

        let noop = d.path().join("noop.mkv");
        Mkv.save(
            &out,
            &noop,
            &[],
            &CoverEdits::KEEP,
            &crate::meta::stage::Stager::new(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&noop).unwrap(),
            std::fs::read(&out).unwrap(),
            "no-op edit must be byte-identical"
        );
        // and same-value writes are no-ops at the plan level too
        let cur = normalize::read(&SCHEMA, &Mkv.load(&out).unwrap().raw).metadata;
        assert!(normalize::plan_writes(&SCHEMA, &cur, &wanted()).is_empty());

        // (7) removing the cover removes cover.* only
        let nocover = d.path().join("nocover.mkv");
        write_edited(
            &out,
            &nocover,
            &wanted(),
            &CoverEdits::still(CoverEdit::Remove),
            &crate::meta::stage::Stager::new(),
        )
        .unwrap();
        assert_eq!(attachment_names(&nocover), ["fake.ttf"]);
        assert!(read_snapshot(&nocover).unwrap().cover.is_none());
        assert_decodes_and_seeks(&nocover);
        check_structure(&nocover);

        // and removing the last non-cover attachment's neighbour keeps tags
        let tags2 = global_tags(&nocover);
        assert_eq!(tags2["format"]["tags"]["CUSTOM_THING"], "hello");
    }

    fn differing_blocks(a: &Path, b: &Path) -> usize {
        const B: usize = crate::meta::stage::PATCH_BLOCK as usize;
        let (x, y) = (std::fs::read(a).unwrap(), std::fs::read(b).unwrap());
        (0..x.len().max(y.len()).div_ceil(B))
            .filter(|i| {
                x.get(i * B..((i + 1) * B).min(x.len())) != y.get(i * B..((i + 1) * B).min(y.len()))
            })
            .count()
    }

    #[test]
    fn void_elements_have_exactly_the_requested_size() {
        for total in [
            2u64, 3, 9, 127, 128, 129, 130, 1000, 16_383, 16_384, 16_385, 20_000, 2_000_000,
        ] {
            let v = ebml::void_bytes(total).unwrap();
            assert_eq!(v.len() as u64, total);
            let e = ebml::scan_slice(&v).unwrap();
            assert_eq!(e.len(), 1, "total {total}");
            assert_eq!((e[0].id, e[0].total()), (id::VOID, total), "total {total}");
        }
    }

    #[test]
    fn once_padded_tag_edits_are_in_place_patches() {
        let Some(()) = tools() else { return };
        for st in [
            crate::meta::stage::Stager::new(),
            crate::meta::stage::Stager::copy_only(),
        ] {
            let d = scratch();
            let src = make_source(&d, &[]);
            let (v0, a0) = (frame_md5(&src, "0:v:0"), frame_md5(&src, "0:a:0"));

            // First edit: Tags grow past their footprint, so the file is written whole.
            let one = d.path().join("one.mkv");
            write_edited(&src, &one, &wanted(), &CoverEdits::KEEP, &st).unwrap();
            check_structure(&one);

            // Second edit: longer text, still fits the padding -> same length, a few blocks.
            let mut w = wanted();
            w.title = Some(
                "A much longer title than before, to make the Tags element grow a little".into(),
            );
            w.description = Some("d ".repeat(200).trim_end().to_owned());
            let two = d.path().join("two.mkv");
            write_edited(&one, &two, &w, &CoverEdits::KEEP, &st).unwrap();
            assert_eq!(
                std::fs::metadata(&one).unwrap().len(),
                std::fs::metadata(&two).unwrap().len()
            );
            let n = differing_blocks(&one, &two);
            assert!((1..=4).contains(&n), "{n} blocks differ");
            assert_eq!(read_snapshot(&two).unwrap().metadata, w);
            check_structure(&two);
            assert_decodes_and_seeks(&two);
            assert_eq!(
                (frame_md5(&two, "0:v:0"), frame_md5(&two, "0:a:0")),
                (v0.clone(), a0.clone())
            );

            // Third edit shrinks again: still in place.
            let three = d.path().join("three.mkv");
            write_edited(&two, &three, &wanted(), &CoverEdits::KEEP, &st).unwrap();
            assert_eq!(
                std::fs::metadata(&two).unwrap().len(),
                std::fs::metadata(&three).unwrap().len()
            );
            assert!(differing_blocks(&two, &three) <= 4);
            assert_eq!(read_snapshot(&three).unwrap().metadata, wanted());
            check_structure(&three);

            // A no-op edit changes nothing at all.
            let four = d.path().join("four.mkv");
            write_edited(&three, &four, &wanted(), &CoverEdits::KEEP, &st).unwrap();
            assert_eq!(
                std::fs::read(&three).unwrap(),
                std::fs::read(&four).unwrap()
            );
        }
    }

    #[test]
    fn swapping_a_cover_is_a_patch_when_it_is_the_only_attachment() {
        let Some(()) = tools() else { return };
        let d = scratch();
        let src = d.path().join("plain.mkv");
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=4:size=320x180:rate=25,noise=alls=30:allf=t",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=4",
            "-c:v",
            "libx264",
            "-g",
            "25",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            src.to_str().unwrap(),
        ]);
        let st = crate::meta::stage::Stager::new();
        let one = d.path().join("one.mkv");
        write_edited(
            &src,
            &one,
            &wanted(),
            &CoverEdits::still(CoverEdit::Set(webp(32, 24))),
            &st,
        )
        .unwrap();
        let two = d.path().join("two.mkv");
        let bigger = {
            let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(96, 64, |x, y| {
                image::Rgb([(x * 5) as u8, (y * 9) as u8, (x ^ y) as u8])
            }));
            Cover {
                mime: "image/webp".into(),
                bytes: crate::meta::cover::encode_webp(&img).unwrap(),
            }
        };
        write_edited(
            &one,
            &two,
            &wanted(),
            &CoverEdits::still(CoverEdit::Set(bigger.clone())),
            &st,
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(&one).unwrap().len(),
            std::fs::metadata(&two).unwrap().len(),
            "fits the padding"
        );
        assert!(differing_blocks(&one, &two) <= 6);
        assert_eq!(
            Mkv.cover(&two, CoverSlot::Still).unwrap().unwrap().bytes,
            bigger.bytes
        );
        check_structure(&two);
        assert_decodes_and_seeks(&two);

        // removing it leaves the layout alone too
        let three = d.path().join("three.mkv");
        write_edited(
            &two,
            &three,
            &wanted(),
            &CoverEdits::still(CoverEdit::Remove),
            &st,
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(&two).unwrap().len(),
            std::fs::metadata(&three).unwrap().len()
        );
        assert!(Mkv.cover(&three, CoverSlot::Still).unwrap().is_none());
        check_structure(&three);
        assert_decodes_and_seeks(&three);
    }

    #[test]
    fn clearing_every_field_empties_it_even_with_fallback_keys() {
        let Some(()) = tools() else { return };
        let d = scratch();
        let src = make_source(&d, &[]);
        let out = d.path().join("cleared.mkv");
        write_edited(
            &src,
            &out,
            &Metadata::default(),
            &CoverEdits::KEEP,
            &crate::meta::stage::Stager::new(),
        )
        .unwrap();
        let snap = read_snapshot(&out).unwrap();
        assert_eq!(snap.metadata, Metadata::default());
        // the Segment title is gone too, the unrelated tag is not
        assert_eq!(global_tags(&out)["format"]["tags"].get("title"), None);
        assert_eq!(global_tags(&out)["format"]["tags"]["CUSTOM_THING"], "hello");
        assert_decodes_and_seeks(&out);
        check_structure(&out);
    }

    #[test]
    fn works_with_cues_in_front() {
        let Some(()) = tools() else { return };
        let d = scratch();
        let src = make_source(&d, &["-cues_to_front", "1"]);
        {
            let o = open(&src).unwrap();
            let cues = o
                .lay
                .children
                .iter()
                .position(|e| e.id == id::CUES)
                .unwrap();
            let cl = o
                .lay
                .children
                .iter()
                .position(|e| e.id == id::CLUSTER)
                .unwrap();
            assert!(cues < cl, "ffmpeg did not put the cues first");
        }
        let v0 = frame_md5(&src, "0:v:0");
        let out = d.path().join("out.mkv");
        write_edited(
            &src,
            &out,
            &wanted(),
            &CoverEdits::still(CoverEdit::Set(webp(40, 40))),
            &crate::meta::stage::Stager::new(),
        )
        .unwrap();
        assert_decodes_and_seeks(&out);
        assert_eq!(frame_md5(&out, "0:v:0"), v0);
        check_structure(&out);
    }

    /// Rewrites every Cluster size field in place as "unknown" (same field width).
    fn make_clusters_unknown(src: &Path, dst: &Path) -> usize {
        let o = open(src).unwrap();
        let mut bytes = std::fs::read(src).unwrap();
        let mut n = 0;
        for e in o.lay.children.iter().filter(|e| e.id == id::CLUSTER) {
            let at = (e.start + 4) as usize;
            let len = (e.hdr - 4) as usize;
            bytes[at] = 0xFF >> (len - 1);
            bytes[at..at + len]
                .iter_mut()
                .skip(1)
                .for_each(|b| *b = 0xFF);
            n += 1;
        }
        std::fs::write(dst, bytes).unwrap();
        n
    }

    fn check_unknown_sized_roundtrip(d: &TempDir, src: &Path, ffmpeg_reads_source: bool) {
        let live = d.path().join("unknown.mkv");
        assert!(make_clusters_unknown(src, &live) > 3);
        let lay = open(&live).unwrap().lay;
        assert!(
            lay.children
                .iter()
                .filter(|e| e.id == id::CLUSTER)
                .all(|e| e.unknown_size)
        );
        assert!(lay.damaged.is_none());
        let v0 = frame_md5(src, "0:v:0");
        if ffmpeg_reads_source {
            // (ffmpeg only accepts unknown-size clusters inside an unknown-size Segment)
            assert_eq!(
                frame_md5(&live, "0:v:0"),
                v0,
                "ffmpeg reads the patched file the same"
            );
        }

        let out = d.path().join("out.mkv");
        write_edited(
            &live,
            &out,
            &wanted(),
            &CoverEdits::still(CoverEdit::Set(webp(20, 20))),
            &crate::meta::stage::Stager::new(),
        )
        .unwrap();
        assert_eq!(read_snapshot(&out).unwrap().metadata, wanted());
        assert_eq!(frame_md5(&out, "0:v:0"), v0);
        assert_eq!(frame_md5(&out, "0:a:0"), frame_md5(src, "0:a:0"));
        assert_decodes_and_seeks(&out);
        check_structure(&out);
        let lay = open(&out).unwrap().lay;
        assert!(
            lay.children.iter().all(|e| !e.unknown_size),
            "clusters now have explicit sizes"
        );
    }

    #[test]
    fn unknown_size_clusters_are_made_explicit_and_cues_follow() {
        let Some(()) = tools() else { return };
        let d = scratch();
        let src = make_source(&d, &[]);
        check_unknown_sized_roundtrip(&d, &src, false);
    }

    #[test]
    fn live_style_file_with_unknown_segment_and_clusters() {
        let Some(()) = tools() else { return };
        let d = scratch();
        let src = make_source(&d, &["-live", "1"]);
        let lay = open(&src).unwrap().lay;
        assert_eq!(lay.data_end, lay.file_len);
        assert!(
            !lay.children.iter().any(|e| e.id == id::CUES),
            "live files have no cues"
        );
        check_unknown_sized_roundtrip(&d, &src, true);
    }

    #[test]
    fn animated_webp_cover_is_kept_as_is() {
        let Some(()) = tools() else { return };
        let d = scratch();
        let src = make_source(&d, &[]);
        let anim = d.path().join("anim.webp");
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=64x48:rate=5",
            "-loop",
            "0",
            anim.to_str().unwrap(),
        ]);
        let bytes = std::fs::read(&anim).unwrap();
        let cover = Cover {
            mime: "image/webp".into(),
            bytes: bytes.clone(),
        };
        let st = crate::meta::stage::Stager::new();
        let edit = |from: &Path, to: &Path, covers: CoverEdits| {
            write_edited(from, to, &Metadata::default(), &covers, &st)
        };
        // The source comes with a `cover.png`; start without it.
        let bare = d.path().join("bare.mkv");
        edit(&src, &bare, CoverEdits::still(CoverEdit::Remove)).unwrap();
        let src = bare;
        let out = d.path().join("out.mkv");

        // An animated WebP is a preview, not a still.
        assert!(matches!(
            edit(&src, &out, CoverEdits::still(CoverEdit::Set(cover.clone()))),
            Err(MetaError::Invalid(_))
        ));
        assert!(matches!(
            edit(&src, &out, CoverEdits::preview(CoverEdit::Set(webp(8, 8)))),
            Err(MetaError::Invalid(_))
        ));

        edit(
            &src,
            &out,
            CoverEdits::preview(CoverEdit::Set(cover.clone())),
        )
        .unwrap();
        let snap = read_snapshot(&out).unwrap();
        assert!(snap.preview.unwrap().animated);
        assert!(snap.cover.is_none());
        assert_eq!(
            Mkv.cover(&out, CoverSlot::Preview).unwrap().unwrap().bytes,
            bytes
        );
        assert_decodes_and_seeks(&out);

        // A still next to it; each slot changes on its own.
        let still = webp(32, 24);
        let both = d.path().join("both.mkv");
        edit(
            &out,
            &both,
            CoverEdits::still(CoverEdit::Set(still.clone())),
        )
        .unwrap();
        let covers = Mkv.covers(&both).unwrap();
        assert_eq!(covers.still.unwrap().bytes, still.bytes);
        assert_eq!(covers.preview.unwrap().bytes, bytes);
        let names = |p: &Path| {
            let mut o = open(p).unwrap();
            let e = first(&o.lay, id::ATTACHMENTS).unwrap();
            tp::read_attachments(&mut o.rd, e)
                .unwrap()
                .files
                .iter()
                .flatten()
                .map(|f| f.name.clone())
                .filter(|n| is_cover_name(n) || is_preview_name(n))
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&both), ["cover.webp", "preview.webp"]);
        let still_only = d.path().join("still.mkv");
        edit(&both, &still_only, CoverEdits::preview(CoverEdit::Remove)).unwrap();
        let snap = read_snapshot(&still_only).unwrap();
        assert!(snap.preview.is_none());
        assert!(!snap.cover.unwrap().animated);
        assert_decodes_and_seeks(&still_only);

        // Older versions stored the preview as an animated `cover.webp`.
        let mut legacy = tp::Edit::new();
        legacy.add_attachment(cover_attachment(&cover, "cover", "Cover").unwrap());
        let plan = tp::plan(
            &mut File::open(&src).unwrap(),
            &legacy,
            &tp::Options::default(),
        )
        .unwrap();
        let old = d.path().join("old.mkv");
        st.execute(&plan, &mut std::fs::File::open(&src).unwrap(), &src, &old)
            .unwrap();
        let snap = read_snapshot(&old).unwrap();
        assert!(snap.cover.is_none());
        assert!(snap.preview.unwrap().animated);
        // Setting a still moves it to `preview.webp`.
        let moved = d.path().join("moved.mkv");
        edit(
            &old,
            &moved,
            CoverEdits::still(CoverEdit::Set(still.clone())),
        )
        .unwrap();
        assert_eq!(names(&moved), ["cover.webp", "preview.webp"]);
        assert_eq!(
            Mkv.cover(&moved, CoverSlot::Preview)
                .unwrap()
                .unwrap()
                .bytes,
            bytes
        );
    }

    #[test]
    fn refuses_damaged_and_multi_segment_files() {
        let Some(()) = tools() else { return };
        let d = scratch();
        let src = make_source(&d, &[]);
        let bytes = std::fs::read(&src).unwrap();

        let cut = d.path().join("cut.mkv");
        std::fs::write(&cut, &bytes[..bytes.len() * 2 / 3]).unwrap();
        assert!(Mkv.load(&cut).is_ok(), "a truncated file can still be read");
        let err = Mkv
            .save(
                &cut,
                &d.path().join("o1.mkv"),
                &[],
                &CoverEdits::KEEP,
                &crate::meta::stage::Stager::new(),
            )
            .unwrap_err();
        assert!(matches!(err, MetaError::Parse(m) if m.contains("damaged")));

        let two = d.path().join("two.mkv");
        std::fs::write(&two, [bytes.clone(), bytes].concat()).unwrap();
        let err = Mkv
            .save(
                &two,
                &d.path().join("o2.mkv"),
                &[],
                &CoverEdits::KEEP,
                &crate::meta::stage::Stager::new(),
            )
            .unwrap_err();
        assert!(
            matches!(err, MetaError::Parse(ref m) if m.contains("more than one Segment")),
            "{err}"
        );

        let junk = d.path().join("junk.mkv");
        std::fs::write(&junk, b"not a matroska file at all").unwrap();
        assert!(matches!(Mkv.load(&junk), Err(MetaError::Parse(_))));
    }
}
