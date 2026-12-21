//! Stream / bitrate / duration info for MP4-family files, read with `tagpatch`'s
//! box reader, never with external programs.
//!
//! Only the headers are read: a top-level box scan (seeking over `mdat`) pulls
//! out `ftyp` and `moov`, and a small walker over the in-memory `moov` reads
//! each track's handler, language, timing tables (`stts`, `stsz`) and first
//! sample entry with its codec configuration (`avcC`, `hvcC`, `av1C`, `esds`).
use std::{fs::File, path::Path};

use bytes::Buf;

use tagpatch::mp4::read::{child, children, header_boxes};

use super::super::{
    MetaError,
    model::{FileInfo, StreamInfo, StreamKind},
};

const MAX_FTYP: u64 = 64 << 10;

pub fn mp4(path: &Path, tag: &mp4ameta::Tag) -> Result<FileInfo, MetaError> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let max_moov = tagpatch::mp4::Options::default().mem_limit;
    let boxes = header_boxes(&mut file, MAX_FTYP, max_moov).map_err(|e| match e {
        // A box that claims more bytes than the file has is a bad file, not an I/O fault.
        tagpatch::Error::Io(io) if io.kind() == std::io::ErrorKind::UnexpectedEof => {
            MetaError::Parse("file ends inside a box".into())
        }
        e => e.into(),
    })?;

    let walked = walk_moov(&boxes.moov);
    if walked.is_empty() {
        return Err(MetaError::Parse("no tracks in moov box".into()));
    }

    let brand = if boxes.ftyp.len() >= 12 {
        String::from_utf8_lossy(&boxes.ftyp[8..12]).into_owned()
    } else {
        tag.filetype().to_owned()
    };

    let mut streams = Vec::with_capacity(walked.len());
    let mut max_dur: f64 = 0.0;
    for w in &walked {
        let s = stream_info(w);
        max_dur = max_dur.max(s.duration);
        streams.push(s);
    }

    let tag_dur = tag.duration().as_secs_f64();
    let duration = [tag_dur, max_dur]
        .into_iter()
        .find(|d| d.is_finite() && *d > 0.0);
    let bit_rate = duration.and_then(|d| rate(size, d));

    // The "main" picture: first video track that is not a still-image cover.
    let main = streams
        .iter()
        .find(|s| s.info.kind == Some(StreamKind::Video) && !s.still)
        .or_else(|| {
            streams
                .iter()
                .find(|s| s.info.kind == Some(StreamKind::Video))
        });

    let mut info = FileInfo {
        container: container_name(&brand).into(),
        size,
        duration_secs: duration,
        bit_rate,
        width: main.and_then(|s| s.info.width),
        height: main.and_then(|s| s.info.height),
        streams: streams.into_iter().map(|s| s.info).collect(),
        ..FileInfo::default()
    };
    let brand = brand.trim();
    if !brand.is_empty() {
        info.extra.insert("brand".into(), brand.to_owned());
    }
    Ok(info)
}

fn container_name(brand: &str) -> &'static str {
    match brand {
        "qt  " => "MOV",
        "M4V " | "M4VH" | "M4VP" => "M4V",
        "M4A " | "M4B " => "M4A",
        _ => "MP4",
    }
}

fn rate(bytes: u64, secs: f64) -> Option<u64> {
    (secs > 0.0 && bytes > 0).then(|| (bytes as f64 * 8.0 / secs).round() as u64)
}

// ---------------------------------------------------------------- box walker

/// What the walker learned about one `trak`.
#[derive(Default)]
struct Walked<'a> {
    handler: [u8; 4],
    language: Option<String>,
    timescale: u64,
    duration: u64,
    /// First sample-entry: fourcc and payload (after the 8-byte box header).
    entry: Option<([u8; 4], &'a [u8])>,
    /// From `stts`, when the track has one: sample count and total ticks.
    timing: Option<(u64, u64)>,
    /// Total sample bytes, from `stsz`.
    bytes: Option<u64>,
    /// `tkhd`'s matrix turns the picture a quarter (a phone video stored
    /// sideways), so it shows with width and height swapped.
    quarter_turn: bool,
}

fn walk_moov(moov_box: &[u8]) -> Vec<Walked<'_>> {
    // `children` understands both 32- and 64-bit box sizes; the single child
    // of the wrapper is the moov payload.
    let Some((_, payload)) = children(moov_box).next() else {
        return Vec::new();
    };
    children(payload)
        .filter(|(n, _)| n == b"trak")
        .map(|(_, trak)| walk_trak(trak))
        .collect()
}

fn walk_trak(trak: &[u8]) -> Walked<'_> {
    let mut w = Walked::default();
    if let Some(tkhd) = child(trak, b"tkhd") {
        // The matrix (a b u / c d v / x y w, 32-bit each) follows the
        // version/flags, the times, track ID and duration (20 bytes, 32 in
        // version 1), then 16 bytes of layer, volume and reserved fields.
        let at = if tkhd.first() == Some(&1) { 52 } else { 40 };
        let cell = |i: usize| {
            tkhd.get(at + 4 * i..)
                .and_then(|mut b| b.try_get_i32().ok())
        };
        w.quarter_turn =
            cell(0) == Some(0) && cell(4) == Some(0) && cell(1).is_some_and(|b| b != 0);
    }
    let Some(mdia) = child(trak, b"mdia") else {
        return w;
    };
    if let Some(mdhd) = child(mdia, b"mdhd") {
        let v1 = mdhd.first() == Some(&1);
        // Past version/flags and the creation and modification dates.
        let mut b = mdhd.get(if v1 { 20 } else { 12 }..).unwrap_or_default();
        if let Ok(scale) = b.try_get_u32() {
            w.timescale = scale.into();
            let dur = if v1 {
                b.try_get_u64()
            } else {
                b.try_get_u32().map(u64::from)
            };
            if let Ok(dur) = dur {
                w.duration = dur;
                w.language = b.try_get_u16().ok().and_then(language);
            }
        }
    }
    if let Some(&h) = child(mdia, b"hdlr").and_then(|b| b.get(8..)?.first_chunk()) {
        w.handler = h;
    }
    let Some(stbl) = child(mdia, b"minf").and_then(|minf| child(minf, b"stbl")) else {
        return w;
    };
    w.entry = child(stbl, b"stsd")
        .and_then(|stsd| stsd.get(8..)) // version/flags + entry count
        .and_then(|entries| children(entries).next());
    // Both full boxes: version/flags, then a count. Table entries are
    // exactly their width, so the plain `get_*` can't run short.
    if let Some(stts) = child(stbl, b"stts").and_then(|b| b.get(4..)) {
        let (count, ticks) = table(stts, 8)
            .map(|mut e| (u64::from(e.get_u32()), u64::from(e.get_u32())))
            .fold((0u64, 0u64), |(c, t), (n, d)| {
                (c.saturating_add(n), t.saturating_add(n * d))
            });
        w.timing = Some((count, ticks));
    }
    if let Some(mut stsz) = child(stbl, b"stsz").and_then(|b| b.get(4..))
        && let Ok(size) = stsz.try_get_u32()
        && stsz.remaining() >= 4
    {
        w.bytes = Some(if size != 0 {
            u64::from(size).saturating_mul(stsz.get_u32().into())
        } else {
            table(stsz, 4)
                .map(|mut e| u64::from(e.get_u32()))
                .fold(0, u64::saturating_add)
        });
    }
    w
}

/// The entries of a table that starts with a 32-bit entry count, `width` bytes each.
fn table(mut b: &[u8], width: usize) -> impl Iterator<Item = &[u8]> {
    let count = b.try_get_u32().unwrap_or(0);
    b.chunks_exact(width).take(count as usize)
}

/// Packed ISO-639-2/T code; QuickTime's legacy numeric codes and `und` are None.
fn language(code: u16) -> Option<String> {
    if code < 0x400 || code & 0x8000 != 0 {
        return None;
    }
    let s: String = [10, 5, 0]
        .iter()
        .map(|sh| char::from(((code >> sh) & 0x1f) as u8 + 0x60))
        .collect();
    (s.chars().all(|c| c.is_ascii_lowercase()) && s != "und" && s != "zxx").then_some(s)
}

// -------------------------------------------------------------- stream infos

struct Stream {
    info: StreamInfo,
    duration: f64,
    /// Looks like a cover image muxed as a one-frame video track.
    still: bool,
}

fn stream_info(w: &Walked<'_>) -> Stream {
    let fourcc = w.entry.map(|(n, _)| n);
    let kind = match &w.handler {
        b"vide" | b"pict" | b"auxv" => StreamKind::Video,
        b"soun" => StreamKind::Audio,
        b"sbtl" | b"subt" | b"text" | b"clcp" => StreamKind::Subtitle,
        _ => StreamKind::Other,
    };
    let mut s = StreamInfo {
        kind: Some(kind),
        language: w.language.clone(),
        ..StreamInfo::default()
    };

    // ---- sample entry
    let mut codec = fourcc.as_ref().and_then(fourcc_name);
    if let Some((name, payload)) = w.entry {
        let be16 = |at: usize| {
            payload
                .get(at..)
                .and_then(|mut b| b.try_get_u16().ok())
                .map(u32::from)
                .filter(|v| *v > 0)
        };
        match kind {
            StreamKind::Video => {
                (s.width, s.height) = if w.quarter_turn {
                    (be16(26), be16(24))
                } else {
                    (be16(24), be16(26))
                };
                // Visual sample entry header is 78 bytes, then config boxes.
                let cfg = payload.get(78..).unwrap_or_default();
                s.profile = match &name {
                    b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => {
                        child(cfg, b"hvcC").and_then(hevc_profile)
                    }
                    b"avc1" | b"avc3" => child(cfg, b"avcC").and_then(avc_profile),
                    b"av01" => child(cfg, b"av1C").and_then(av1_profile),
                    _ => None,
                };
                if &name == b"mp4v" {
                    codec = esds(cfg)
                        .and_then(|(oti, _)| video_object_type(oti))
                        .or(codec);
                }
            }
            StreamKind::Audio => {
                s.channels = be16(16);
                s.sample_rate = be16(24);
                // QuickTime sound entries v1 and v2 are longer; v2 moves the rate and channels.
                let cfg_at = match be16(8) {
                    Some(1) => 44,
                    Some(2) => {
                        let rate = payload.get(32..).and_then(|mut b| b.try_get_f64().ok());
                        s.sample_rate = rate
                            .filter(|r| *r >= 1.0 && *r < 1e7)
                            .map(|r| r.round() as u32);
                        s.channels = payload
                            .get(40..)
                            .and_then(|mut b| b.try_get_u32().ok())
                            .filter(|c| *c > 0);
                        64
                    }
                    _ => 28,
                };
                let cfg = payload.get(cfg_at..).unwrap_or_default();
                match &name {
                    b"mp4a" => {
                        if let Some((oti, dsi)) = esds(cfg) {
                            if matches!(oti, 0x69 | 0x6B) {
                                codec = Some("MP3");
                            } else if let Some(asc) = audio_specific_config(dsi) {
                                s.channels = asc.channels.or(s.channels);
                                s.sample_rate = asc.sample_rate.or(s.sample_rate);
                                s.profile = aac_profile(asc.object_type).map(str::to_owned);
                            }
                        }
                    }
                    // Opus always decodes at 48 kHz, whatever the input rate was.
                    b"Opus" => s.sample_rate = Some(48_000),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    s.codec = match (codec, fourcc) {
        (Some(c), _) => c.to_owned(),
        (None, Some(f)) if !fourcc_text(f).is_empty() => fourcc_text(f),
        _ => "unknown".to_owned(),
    };

    // ---- timing tables: duration, fps, bit rate
    let mut duration = if w.timescale > 0 {
        w.duration as f64 / w.timescale as f64
    } else {
        0.0
    };
    let mut still = false;
    if let Some((count, ticks)) = w.timing {
        if w.timescale > 0 && ticks > 0 {
            let secs = ticks as f64 / w.timescale as f64;
            duration = secs;
            if kind == StreamKind::Video && count >= 2 {
                s.fps = Some((count as f64 / secs * 1000.0).round() / 1000.0);
            }
        }
        still = kind == StreamKind::Video && count <= 1;
        s.bit_rate = w.bytes.and_then(|b| rate(b, duration));
    }
    if matches!(s.codec.as_str(), "MJPEG" | "PNG") {
        still = true;
    }
    Stream {
        info: s,
        duration,
        still,
    }
}

/// The `esds` among `config_boxes`: the DecoderConfigDescriptor's
/// objectTypeIndication and its DecoderSpecificInfo (empty when absent).
fn esds(config_boxes: &[u8]) -> Option<(u8, &[u8])> {
    let esds = child(config_boxes, b"esds")?.get(4..)?; // skip version/flags
    // ES_Descriptor (0x03) -> DecoderConfigDescriptor (0x04) -> DecoderSpecificInfo (0x05).
    fn desc(d: &[u8]) -> Option<(u8, &[u8])> {
        let tag = *d.first()?;
        let (mut len, mut i) = (0usize, 1);
        loop {
            let b = *d.get(i)?;
            len = (len << 7) | usize::from(b & 0x7f);
            i += 1;
            if b & 0x80 == 0 || i > 5 {
                break;
            }
        }
        Some((tag, d.get(i..i + len)?))
    }
    let (tag, es) = desc(esds)?;
    if tag != 0x03 {
        return None;
    }
    let flags = *es.get(2)?;
    let mut at = 3;
    if flags & 0x80 != 0 {
        at += 2;
    }
    if flags & 0x40 != 0 {
        at += 1 + usize::from(*es.get(at)?);
    }
    if flags & 0x20 != 0 {
        at += 2;
    }
    let (tag, dc) = desc(es.get(at..)?)?;
    if tag != 0x04 {
        return None;
    }
    // objectTypeIndication, streamType, bufferSizeDB (3), maxBitrate, avgBitrate.
    let dsi = dc
        .get(13..)
        .and_then(desc)
        .filter(|(tag, _)| *tag == 0x05)
        .map_or(&[][..], |(_, d)| d);
    Some((*dc.first()?, dsi))
}

/// MPEG-4 Systems object types an `mp4v` entry can carry.
fn video_object_type(oti: u8) -> Option<&'static str> {
    Some(match oti {
        0x20 => "MPEG-4 Visual",
        0x21 => "H.264",
        0x60..=0x65 => "MPEG-2 Video",
        0x6A => "MPEG-1 Video",
        0x6C => "MJPEG",
        0x6D => "PNG",
        _ => return None,
    })
}

/// What an AAC AudioSpecificConfig (ISO/IEC 14496-3, 1.6.2.1) says.
struct Asc {
    object_type: u16,
    sample_rate: Option<u32>,
    channels: Option<u32>,
}

fn audio_specific_config(b: &[u8]) -> Option<Asc> {
    let mut at = 0usize;
    let mut take = |n: usize| -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let bit = (b.get(at / 8)? >> (7 - at % 8)) & 1;
            v = (v << 1) | u32::from(bit);
            at += 1;
        }
        Some(v)
    };
    const RATES: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let object_type = |take: &mut dyn FnMut(usize) -> Option<u32>| match take(5)? {
        31 => Some(32 + take(6)?),
        t => Some(t),
    };
    let rate = |take: &mut dyn FnMut(usize) -> Option<u32>| match take(4)? {
        15 => take(24),
        i => RATES.get(i as usize).copied(),
    };
    let ot = object_type(&mut take)?;
    let mut sample_rate = rate(&mut take);
    let channels = match take(4)? {
        c @ 1..=6 => Some(c),
        7 => Some(8),
        _ => None,
    };
    // Explicit HE-AAC (SBR, PS): the output rate follows.
    if matches!(ot, 5 | 29) {
        sample_rate = rate(&mut take);
    }
    Some(Asc {
        object_type: u16::try_from(ot).ok()?,
        sample_rate: sample_rate.filter(|r| *r > 0),
        channels,
    })
}

fn fourcc_name(f: &[u8; 4]) -> Option<&'static str> {
    Some(match f {
        b"avc1" | b"avc3" => "H.264",
        b"hvc1" | b"hev1" => "H.265",
        b"dvh1" | b"dvhe" => "Dolby Vision (HEVC)",
        b"av01" => "AV1",
        b"vp09" => "VP9",
        b"vp08" => "VP8",
        b"mp4v" => "MPEG-4 Visual",
        b"s263" | b"h263" => "H.263",
        b"jpeg" | b"mjpa" | b"mjpb" => "MJPEG",
        b"png " => "PNG",
        b"apch" | b"apcn" | b"apcs" | b"apco" | b"ap4h" | b"ap4x" => "ProRes",
        b"mp4a" => "AAC",
        b"ac-3" => "AC-3",
        b"ec-3" => "E-AC-3",
        b"Opus" => "Opus",
        b"fLaC" => "FLAC",
        b"alac" => "ALAC",
        b".mp3" => "MP3",
        b"sowt" | b"twos" | b"lpcm" | b"in24" | b"fl32" | b"fl64" => "PCM",
        b"mhm1" | b"mhm2" => "MPEG-H",
        b"tx3g" => "Timed Text",
        b"wvtt" => "WebVTT",
        b"stpp" => "TTML",
        b"c608" | b"c708" => "CEA-608/708",
        _ => return None,
    })
}

fn fourcc_text(f: [u8; 4]) -> String {
    f.iter()
        .map(|b| {
            if b.is_ascii_graphic() || *b == b' ' {
                *b as char
            } else {
                '?'
            }
        })
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn aac_profile(object_type: u16) -> Option<&'static str> {
    Some(match object_type {
        1 => "Main",
        2 => "LC",
        3 => "SSR",
        4 => "LTP",
        5 => "HE-AAC",
        23 => "LD",
        29 => "HE-AACv2",
        39 => "ELD",
        42 => "xHE-AAC",
        _ => return None,
    })
}

/// `avcC` body: version, profile_idc, constraint flags, level_idc, ...
fn avc_profile(avcc: &[u8]) -> Option<String> {
    let [_, profile, compat, level, ..] = *avcc else {
        return None;
    };
    let name = match profile {
        66 if compat & 0x40 != 0 => "Constrained Baseline",
        66 => "Baseline",
        77 => "Main",
        88 => "Extended",
        100 => "High",
        110 => "High 10",
        122 => "High 4:2:2",
        244 => "High 4:4:4 Predictive",
        44 => "CAVLC 4:4:4 Intra",
        118 => "Multiview High",
        128 => "Stereo High",
        _ => return None,
    };
    Some(match level {
        9 => format!("{name}@L1b"),
        l => format!("{name}@L{}.{}", l / 10, l % 10),
    })
}

/// `av1C` body: marker and version, then seq_profile (3 bits) and
/// seq_level_idx_0 (5 bits).
fn av1_profile(av1c: &[u8]) -> Option<String> {
    let b = *av1c.get(1)?;
    let (profile, level) = (b >> 5, b & 0x1f);
    let name = match profile {
        0 => "Main",
        1 => "High",
        2 => "Professional",
        _ => return None,
    };
    Some(format!("{name}@L{}.{}", 2 + (level >> 2), level & 3))
}

/// `hvcC` body: version, space/tier/profile, 4 compat bytes, 6 constraint
/// bytes, general_level_idc (30 x level).
fn hevc_profile(hvcc: &[u8]) -> Option<String> {
    if hvcc.len() < 13 {
        return None;
    }
    let name = match hvcc[1] & 0x1f {
        1 => "Main",
        2 => "Main 10",
        3 => "Main Still Picture",
        4 => "Range Extensions",
        5 => "High Throughput",
        9 => "Screen Content",
        _ => return None,
    };
    let tier = if hvcc[1] & 0x20 != 0 { "High" } else { "Main" };
    let level = u32::from(hvcc[12]);
    Some(format!(
        "{name}@L{}.{} ({tier} tier)",
        level / 30,
        (level % 30) / 3
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{have_ffmpeg, scratch};
    fn have_encoder(name: &str) -> bool {
        crate::testutil::ffmpeg_stdout(&["-encoders"])
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some(name))
    }

    use crate::testutil::ffmpeg as ff;

    fn info_of(path: &Path) -> FileInfo {
        let tag = mp4ameta::Tag::read_from_path(path).unwrap();
        mp4(path, &tag).unwrap()
    }

    const V: &str = "testsrc2=size=320x180:rate=25:duration=2";
    const A: &str = "sine=frequency=440:sample_rate=48000:duration=2";

    #[test]
    fn a_quarter_turn_swaps_the_size() {
        if !have_ffmpeg() || !have_encoder("libx264") {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let flat = dir.join("flat.mp4");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            V,
            "-c:v",
            "libx264",
            flat.to_str().unwrap(),
        ]);
        for (turn, shape) in [("90", (180, 320)), ("-90", (180, 320)), ("180", (320, 180))] {
            let out = dir.join(format!("turned{turn}.mp4"));
            ff(&[
                "-display_rotation",
                turn,
                "-i",
                flat.to_str().unwrap(),
                "-c",
                "copy",
                out.to_str().unwrap(),
            ]);
            let i = info_of(&out);
            assert_eq!(
                (i.width, i.height),
                (Some(shape.0), Some(shape.1)),
                "{turn}"
            );
        }
    }

    #[test]
    fn h264_and_aac() {
        if !have_ffmpeg() || !have_encoder("libx264") {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let out = dir.join("a.mp4");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            V,
            "-f",
            "lavfi",
            "-i",
            A,
            "-c:v",
            "libx264",
            "-profile:v",
            "high",
            "-level",
            "4.1",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-metadata:s:a:0",
            "language=eng",
            out.to_str().unwrap(),
        ]);
        let i = info_of(&out);
        assert_eq!(i.container, "MP4");
        assert_eq!(i.size, std::fs::metadata(&out).unwrap().len());
        let d = i.duration_secs.unwrap();
        assert!((1.9..2.2).contains(&d), "duration {d}");
        let br = i.bit_rate.unwrap();
        assert_eq!(br, (i.size as f64 * 8.0 / d).round() as u64);
        assert_eq!((i.width, i.height), (Some(320), Some(180)));
        assert_eq!(i.streams.len(), 2);

        let v = &i.streams[0];
        assert_eq!(v.kind, Some(StreamKind::Video));
        assert_eq!(v.codec, "H.264");
        assert_eq!(v.profile.as_deref(), Some("High@L4.1"));
        assert_eq!((v.width, v.height), (Some(320), Some(180)));
        let fps = v.fps.unwrap();
        assert!((fps - 25.0).abs() < 0.01, "fps {fps}");
        assert!(v.bit_rate.unwrap() > 0);

        let a = &i.streams[1];
        assert_eq!(a.kind, Some(StreamKind::Audio));
        assert_eq!(a.codec, "AAC");
        assert_eq!(a.profile.as_deref(), Some("LC"));
        assert_eq!((a.channels, a.sample_rate), (Some(2), Some(48_000)));
        assert_eq!(a.language.as_deref(), Some("eng"));
        assert!(a.bit_rate.unwrap() > 1_000);
        assert_eq!(a.fps, None);
    }

    #[test]
    fn hevc_av1_vp9_are_described() {
        if !have_ffmpeg() {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let cases = [
            (
                "libx265",
                "H.265",
                Some(&["-tag:v", "hvc1", "-preset", "ultrafast"][..]),
            ),
            ("libsvtav1", "AV1", None),
            ("libvpx-vp9", "VP9", None),
        ];
        for (enc, name, extra) in cases {
            if !have_encoder(enc) {
                continue;
            }
            let out = dir.join(format!("{enc}.mp4"));
            let mut args = vec!["-f", "lavfi", "-i", V, "-c:v", enc, "-pix_fmt", "yuv420p"];
            args.extend(extra.unwrap_or(&[]));
            args.push(out.to_str().unwrap());
            ff(&args);
            let i = info_of(&out);
            assert_eq!(i.streams.len(), 1, "{enc}");
            let v = &i.streams[0];
            assert_eq!(v.kind, Some(StreamKind::Video), "{enc}");
            assert_eq!(v.codec, name, "{enc}");
            assert_eq!((v.width, v.height), (Some(320), Some(180)), "{enc}");
            assert!((v.fps.unwrap() - 25.0).abs() < 0.01, "{enc}");
            if enc == "libx265" {
                let p = v.profile.as_deref().unwrap();
                assert!(p.starts_with("Main@L"), "profile {p}");
            }
            if enc == "libsvtav1" {
                assert!(v.profile.as_deref().unwrap().starts_with("Main@L"));
            }
        }
    }

    #[test]
    fn two_audio_tracks_keep_order_and_language() {
        if !have_ffmpeg() || !have_encoder("libx264") {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let out = dir.join("two.mp4");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            V,
            "-f",
            "lavfi",
            "-i",
            A,
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=44100:duration=2",
            "-map",
            "0",
            "-map",
            "1",
            "-map",
            "2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ac:a:1",
            "1",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=jpn",
            out.to_str().unwrap(),
        ]);
        let i = info_of(&out);
        let audio: Vec<_> = i
            .streams
            .iter()
            .filter(|s| s.kind == Some(StreamKind::Audio))
            .collect();
        assert_eq!(audio.len(), 2);
        assert_eq!(audio[0].language.as_deref(), Some("eng"));
        assert_eq!(
            (audio[0].channels, audio[0].sample_rate),
            (Some(1), Some(48_000))
        );
        assert_eq!(audio[1].language.as_deref(), Some("jpn"));
        assert_eq!(
            (audio[1].channels, audio[1].sample_rate),
            (Some(1), Some(44_100))
        );
    }

    #[test]
    fn ac3_and_opus_audio_names() {
        if !have_ffmpeg() {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        for (enc, name) in [
            ("ac3", "AC-3"),
            ("eac3", "E-AC-3"),
            ("libopus", "Opus"),
            ("flac", "FLAC"),
            ("libmp3lame", "MP3"),
            ("alac", "ALAC"),
        ] {
            if !have_encoder(enc) {
                continue;
            }
            let out = dir.join(format!("{enc}.mp4"));
            ff(&[
                "-f",
                "lavfi",
                "-i",
                A,
                "-c:a",
                enc,
                "-strict",
                "-2",
                "-ac",
                "2",
                out.to_str().unwrap(),
            ]);
            let i = info_of(&out);
            assert_eq!(i.streams.len(), 1, "{enc}");
            let a = &i.streams[0];
            assert_eq!(a.kind, Some(StreamKind::Audio), "{enc}");
            assert_eq!(a.codec, name, "{enc}");
            assert_eq!(a.channels, Some(2), "{enc}");
            assert_eq!(a.sample_rate, Some(48_000), "{enc}");
            assert_eq!(i.width, None);
        }
    }

    #[test]
    fn cover_track_does_not_define_the_picture_size() {
        if !have_ffmpeg() || !have_encoder("libx264") {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let cover = dir.join("c.png");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=100x100",
            "-frames:v",
            "1",
            cover.to_str().unwrap(),
        ]);
        let out = dir.join("covered.mp4");
        // A one-frame image track listed first, so a naive "first video
        // track" would pick it (ffmpeg's own attached_pic goes to `covr`, not
        // a track, so mux a plain still-image video track instead).
        ff(&[
            "-i",
            cover.to_str().unwrap(),
            "-f",
            "lavfi",
            "-i",
            V,
            "-map",
            "0",
            "-map",
            "1",
            "-c:v:0",
            "mjpeg",
            "-c:v:1",
            "libx264",
            "-pix_fmt:v:1",
            "yuv420p",
            "-strict",
            "-2",
            out.to_str().unwrap(),
        ]);
        let i = info_of(&out);
        assert_eq!(i.streams.len(), 2);
        assert_eq!((i.width, i.height), (Some(320), Some(180)));
        assert_eq!(i.streams[0].codec, "MJPEG");
        assert_eq!(i.streams[0].fps, None);
    }

    #[test]
    fn fragmented_and_moov_at_end_files_work() {
        if !have_ffmpeg() || !have_encoder("libx264") {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let base = [
            "-f", "lavfi", "-i", V, "-c:v", "libx264", "-pix_fmt", "yuv420p",
        ];
        let frag = dir.join("frag.mp4");
        let mut a = base.to_vec();
        a.extend([
            "-movflags",
            "frag_keyframe+empty_moov",
            frag.to_str().unwrap(),
        ]);
        ff(&a);
        let i = info_of(&frag);
        assert_eq!(i.streams.len(), 1);
        assert_eq!(i.streams[0].codec, "H.264");
        assert_eq!((i.width, i.height), (Some(320), Some(180)));

        let plain = dir.join("plain.mp4"); // ffmpeg's default puts moov at the end
        let mut a = base.to_vec();
        a.push(plain.to_str().unwrap());
        ff(&a);
        assert_eq!(info_of(&plain).streams[0].codec, "H.264");
    }

    #[test]
    fn m4v_and_mov_brands() {
        assert_eq!(container_name("qt  "), "MOV");
        assert_eq!(container_name("M4V "), "M4V");
        assert_eq!(container_name("isom"), "MP4");
    }

    #[test]
    fn damaged_videos_are_errors_not_panics() {
        if !have_ffmpeg() {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        // Small files whose headers are a good share of the bytes.
        let mut sources = Vec::new();
        for (name, extra) in [
            ("src.mp4", &["-movflags", "+faststart"][..]),
            ("tail.mp4", &[][..]),
            ("src.mkv", &[][..]),
        ] {
            let out = dir.join(name);
            let mut args = vec!["-f", "lavfi", "-i", V, "-f", "lavfi", "-i", A];
            args.extend(["-t", "0.5", "-c:v", "mpeg4", "-c:a", "aac"]);
            args.extend(["-metadata", "title=T"]);
            args.extend(extra);
            args.push(out.to_str().unwrap());
            ff(&args);
            sources.push((name, std::fs::read(&out).unwrap()));
        }
        let mut rng = testmedia::Rng::new(1);
        let mut next = move |n: usize| rng.below(n);
        for (name, src) in &sources {
            let ext = name.rsplit('.').next().unwrap();
            let f = dir.join(format!("damaged.{ext}"));
            for round in 0..150 {
                let mut bytes = src.clone();
                // Mostly where the headers are: the start, and the tail (a
                // moov written last).
                let window = 4096.min(bytes.len());
                for _ in 0..1 + next(4) {
                    let at = if next(2) == 0 {
                        next(window)
                    } else {
                        bytes.len() - 1 - next(window)
                    };
                    match next(4) {
                        0 => bytes[at] = 0xFF,
                        1 => bytes[at] ^= 1 << next(8),
                        2 => bytes[at] = 0,
                        _ => bytes.truncate(at.max(1)),
                    }
                    if bytes.len() <= window {
                        break;
                    }
                }
                std::fs::write(&f, &bytes).unwrap();
                let read = std::panic::catch_unwind(|| crate::meta::read_snapshot(&f));
                assert!(read.is_ok(), "{name}, round {round} panicked");
            }
        }
    }

    #[test]
    fn garbage_is_a_parse_error() {
        let tmp = scratch();
        let dir = tmp.path();
        let f = dir.join("junk.mp4");
        let tag = mp4ameta::Tag::default();
        for bytes in [
            &b""[..],
            b"not an mp4 at all, just text........",
            &[0, 0, 0, 1, b'm', b'o', b'o', b'v'],
        ] {
            std::fs::write(&f, bytes).unwrap();
            assert!(
                matches!(mp4(&f, &tag), Err(MetaError::Parse(_))),
                "{bytes:?}"
            );
        }
    }

    #[test]
    fn aac_configs() {
        // LC, 48 kHz, stereo.
        let lc = audio_specific_config(&[0x11, 0x90]).unwrap();
        assert_eq!(
            (lc.object_type, lc.sample_rate, lc.channels),
            (2, Some(48_000), Some(2))
        );
        // Explicit HE-AAC: 24 kHz core, 48 kHz output, stereo.
        let he = audio_specific_config(&[0x2B, 0x11, 0x88]).unwrap();
        assert_eq!(
            (he.object_type, he.sample_rate, he.channels),
            (5, Some(48_000), Some(2))
        );
        assert!(audio_specific_config(&[0x11]).is_none());
    }

    #[test]
    fn avc_and_hevc_profile_tables() {
        assert_eq!(avc_profile(&[1, 100, 0, 41]).as_deref(), Some("High@L4.1"));
        assert_eq!(
            avc_profile(&[1, 66, 0x40, 30]).as_deref(),
            Some("Constrained Baseline@L3.0")
        );
        assert_eq!(avc_profile(&[1, 100]), None);
        let mut h = [0u8; 13];
        h[1] = 2;
        h[12] = 123;
        assert_eq!(
            hevc_profile(&h).as_deref(),
            Some("Main 10@L4.1 (Main tier)")
        );
        assert_eq!(av1_profile(&[0x81, 0x08]).as_deref(), Some("Main@L4.0"));
        assert_eq!(language(0x15c7).as_deref(), Some("eng"));
        assert_eq!(language(0x55c4), None); // und
    }
}
