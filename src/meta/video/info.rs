//! Stream / bitrate / duration info for video files, from library parsers
//! (`mp4parse`, `mkv-element`), never from external programs.
//!
//! MP4: only the headers are read. A top-level box scan (seeking over `mdat`)
//! pulls out `ftyp` and `moov`; those are handed to `mp4parse`, which is robust
//! against AV1/HEVC/VP9 sample entries. `mp4parse` does not expose everything
//! (sample-entry fourcc of codecs it does not know, track language, HEVC
//! config), so a tiny box walker over the same in-memory `moov` fills the gaps
//! and doubles as the fallback when `mp4parse` rejects the whole movie.
use std::{
    fs::File,
    io::{Cursor, Read, Seek, SeekFrom},
    path::Path,
};

use mp4parse::{AudioCodecSpecific, CodecType, SampleEntry, Track, TrackType, VideoCodecSpecific};

use super::super::{
    MetaError,
    model::{FileInfo, StreamInfo, StreamKind},
};

/// A `moov` bigger than this is treated as corrupt rather than loaded.
const MAX_MOOV: u64 = 512 << 20;
const MAX_FTYP: u64 = 64 << 10;

pub fn mp4(path: &Path, tag: &mp4ameta::Tag) -> Result<FileInfo, MetaError> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let boxes = scan_top_level(&mut file, size).map_err(|e| match e {
        // A box that claims more bytes than the file has is a bad file, not an I/O fault.
        MetaError::Io(io) if io.kind() == std::io::ErrorKind::UnexpectedEof => {
            MetaError::Parse("file ends inside a box".into())
        }
        e => e,
    })?;

    let walked = walk_moov(&boxes.moov);
    // mp4parse wants ftyp + moov as one stream; mdat is deliberately absent.
    let mut stream = boxes.ftyp.clone();
    stream.extend_from_slice(&boxes.moov);
    let parsed = match mp4parse::read_mp4(&mut Cursor::new(stream)) {
        Ok(ctx) => Some(ctx),
        Err(e) => {
            tracing::debug!(path = %path.display(), error = ?e, "mp4parse rejected the movie; using the box walker only");
            None
        }
    };
    if walked.is_empty() && parsed.as_ref().is_none_or(|c| c.tracks.is_empty()) {
        return Err(MetaError::Parse("no tracks in moov box".into()));
    }
    // Pair walker tracks with mp4parse tracks by position; if the counts
    // disagree the pairing would be a guess, so drop mp4parse's view.
    let parsed_tracks: Vec<&Track> = match &parsed {
        Some(c) if c.tracks.len() == walked.len() => c.tracks.iter().collect(),
        _ => Vec::new(),
    };

    let brand = if boxes.ftyp.len() >= 12 {
        String::from_utf8_lossy(&boxes.ftyp[8..12]).into_owned()
    } else {
        tag.filetype().to_owned()
    };

    let mut streams = Vec::with_capacity(walked.len());
    let mut max_dur: f64 = 0.0;
    for (i, w) in walked.iter().enumerate() {
        let s = stream_info(w, parsed_tracks.get(i).copied());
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

// ------------------------------------------------------------------ box scan

struct TopLevel {
    /// Complete `ftyp` box (header included); empty when the file has none.
    ftyp: Vec<u8>,
    /// Complete `moov` box (header included).
    moov: Vec<u8>,
}

/// Walks top-level box headers, seeking over everything but `ftyp` / `moov`.
fn scan_top_level(file: &mut File, len: u64) -> Result<TopLevel, MetaError> {
    let mut ftyp = Vec::new();
    let mut pos = 0u64;
    while pos + 8 <= len {
        file.seek(SeekFrom::Start(pos))?;
        let mut head = [0u8; 16];
        file.read_exact(&mut head[..8])?;
        let mut size = u64::from(u32::from_be_bytes(head[..4].try_into().unwrap()));
        let name: [u8; 4] = head[4..8].try_into().unwrap();
        let mut header_len = 8u64;
        if size == 1 {
            file.read_exact(&mut head[8..16])?;
            size = u64::from_be_bytes(head[8..16].try_into().unwrap());
            header_len = 16;
        } else if size == 0 {
            size = len - pos; // extends to the end of the file
        }
        if size < header_len {
            return Err(MetaError::Parse(format!(
                "corrupt box size at offset {pos}"
            )));
        }
        let end = pos.saturating_add(size);
        match &name {
            b"ftyp" if size <= MAX_FTYP && ftyp.is_empty() && end <= len => {
                file.seek(SeekFrom::Start(pos))?;
                ftyp = vec![0; size as usize];
                file.read_exact(&mut ftyp)?;
            }
            b"moov" => {
                // A truncated moov is unusable; do not pretend otherwise.
                if size > MAX_MOOV || end > len {
                    return Err(MetaError::Parse(
                        "moov box is truncated or too large".into(),
                    ));
                }
                file.seek(SeekFrom::Start(pos))?;
                let mut moov = vec![0; size as usize];
                file.read_exact(&mut moov)?;
                return Ok(TopLevel { ftyp, moov });
            }
            _ => {}
        }
        pos = end;
    }
    Err(MetaError::Parse("not an MP4 file (no moov box)".into()))
}

// ---------------------------------------------------------------- box walker

/// Children of a box payload as `(fourcc, payload)`, stopping at the first
/// malformed header.
fn children(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        if rest.len() < 8 {
            return None;
        }
        let size = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        let name: [u8; 4] = rest[4..8].try_into().unwrap();
        let (hl, size) = match size {
            0 => (8, rest.len()),
            1 if rest.len() >= 16 => {
                let big = u64::from_be_bytes(rest[8..16].try_into().unwrap());
                (16, usize::try_from(big).ok()?)
            }
            n => (8, n),
        };
        if size < hl || size > rest.len() {
            return None;
        }
        let payload = &rest[hl..size];
        rest = &rest[size..];
        Some((name, payload))
    })
}

fn child<'a>(data: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
    children(data).find(|(n, _)| n == name).map(|(_, p)| p)
}

/// What the walker learned about one `trak`.
#[derive(Default)]
struct Walked<'a> {
    handler: [u8; 4],
    language: Option<String>,
    timescale: u64,
    duration: u64,
    /// First sample-entry: fourcc and payload (after the 8-byte box header).
    entry: Option<([u8; 4], &'a [u8])>,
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
    let Some(mdia) = child(trak, b"mdia") else {
        return w;
    };
    if let Some(mdhd) = child(mdia, b"mdhd") {
        let v1 = mdhd.first() == Some(&1);
        let (scale_at, dur_len) = if v1 { (20, 8) } else { (12, 4) };
        if let Some(b) = mdhd.get(scale_at..scale_at + 4) {
            w.timescale = u64::from(u32::from_be_bytes(b.try_into().unwrap()));
        }
        let dur_at = scale_at + 4;
        if let Some(b) = mdhd.get(dur_at..dur_at + dur_len) {
            w.duration = if v1 {
                u64::from_be_bytes(b.try_into().unwrap())
            } else {
                u64::from(u32::from_be_bytes(b.try_into().unwrap()))
            };
        }
        let lang_at = dur_at + dur_len;
        if let Some(b) = mdhd.get(lang_at..lang_at + 2) {
            w.language = language(u16::from_be_bytes(b.try_into().unwrap()));
        }
    }
    if let Some(hdlr) = child(mdia, b"hdlr")
        && let Some(b) = hdlr.get(8..12)
    {
        w.handler = b.try_into().unwrap();
    }
    w.entry = child(mdia, b"minf")
        .and_then(|minf| child(minf, b"stbl"))
        .and_then(|stbl| child(stbl, b"stsd"))
        .and_then(|stsd| stsd.get(8..)) // version/flags + entry count
        .and_then(|entries| children(entries).next());
    w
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

fn stream_info(w: &Walked<'_>, p: Option<&Track>) -> Stream {
    let fourcc = w.entry.map(|(n, _)| n);
    let fourcc_str = fourcc.map(fourcc_text).unwrap_or_default();

    let kind = match p.map(|t| &t.track_type) {
        Some(TrackType::Video | TrackType::AuxiliaryVideo | TrackType::Picture) => {
            Some(StreamKind::Video)
        }
        Some(TrackType::Audio) => Some(StreamKind::Audio),
        _ => match &w.handler {
            b"vide" => Some(StreamKind::Video),
            b"soun" => Some(StreamKind::Audio),
            b"sbtl" | b"subt" | b"text" | b"clcp" => Some(StreamKind::Subtitle),
            _ => Some(StreamKind::Other),
        },
    };

    let mut s = StreamInfo {
        kind,
        codec: String::new(),
        language: w.language.clone(),
        ..StreamInfo::default()
    };

    // ---- sample entry (mp4parse's view, then the walker's raw view)
    let entry = p
        .and_then(|t| t.stsd.as_ref())
        .and_then(|d| d.descriptions.first());
    let mut codec_override = None;
    match entry {
        Some(SampleEntry::Video(v)) => {
            s.width = Some(u32::from(v.width)).filter(|w| *w > 0);
            s.height = Some(u32::from(v.height)).filter(|h| *h > 0);
            match &v.codec_specific {
                VideoCodecSpecific::AVCConfig(c) => s.profile = avc_profile(c),
                VideoCodecSpecific::AV1Config(c) => {
                    s.profile = Some(format!(
                        "{}@L{}.{}",
                        match c.profile {
                            0 => "Main",
                            1 => "High",
                            2 => "Professional",
                            _ => "?",
                        },
                        2 + (c.level >> 2),
                        c.level & 3
                    ));
                }
                VideoCodecSpecific::VPxConfig(_)
                | VideoCodecSpecific::ESDSConfig(_)
                | VideoCodecSpecific::H263Config(_) => {}
            }
        }
        Some(SampleEntry::Audio(a)) => {
            s.channels = Some(a.channelcount).filter(|c| *c > 0);
            s.sample_rate = Some(a.samplerate as u32).filter(|r| *r > 0);
            match &a.codec_specific {
                AudioCodecSpecific::ES_Descriptor(es) => {
                    if let Some(c) = es.audio_channel_count.filter(|c| *c > 0) {
                        s.channels = Some(u32::from(c));
                    }
                    if let Some(r) = es.audio_sample_rate.filter(|r| *r > 0) {
                        s.sample_rate = Some(r);
                    }
                    if a.codec_type == CodecType::AAC {
                        let ot = es
                            .extended_audio_object_type
                            .filter(|t| matches!(t, 5 | 29))
                            .or(es.audio_object_type);
                        s.profile = ot.and_then(aac_profile).map(str::to_owned);
                    }
                }
                AudioCodecSpecific::OpusSpecificBox(_) => s.sample_rate = Some(48_000),
                _ => {}
            }
            codec_override = codec_type_name(a.codec_type);
        }
        Some(SampleEntry::Unknown) | None => {}
    }
    if let Some(v) = entry.and_then(|e| match e {
        SampleEntry::Video(v) => Some(v.codec_type),
        _ => None,
    }) {
        codec_override = codec_type_name(v);
    }

    // Raw sample-entry fallbacks for codecs mp4parse does not describe.
    if let Some((name, payload)) = w.entry {
        match kind {
            Some(StreamKind::Video) => {
                if s.width.is_none() || s.height.is_none() {
                    let dim = |at: usize| {
                        payload
                            .get(at..at + 2)
                            .map(|b| u32::from(u16::from_be_bytes(b.try_into().unwrap())))
                            .filter(|v| *v > 0)
                    };
                    s.width = s.width.or_else(|| dim(24));
                    s.height = s.height.or_else(|| dim(26));
                }
                if s.profile.is_none() {
                    // Visual sample entry header is 78 bytes, then config boxes.
                    let cfg = payload.get(78..).unwrap_or_default();
                    s.profile = match &name {
                        b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => {
                            child(cfg, b"hvcC").and_then(hevc_profile)
                        }
                        b"avc1" | b"avc3" => child(cfg, b"avcC").and_then(avc_profile),
                        _ => None,
                    };
                }
            }
            Some(StreamKind::Audio)
                if (s.channels.is_none() || s.sample_rate.is_none()) && payload.len() >= 28 =>
            {
                let ch = u32::from(u16::from_be_bytes(payload[16..18].try_into().unwrap()));
                let sr = u32::from(u16::from_be_bytes(payload[24..26].try_into().unwrap()));
                s.channels = s.channels.or_else(|| Some(ch).filter(|c| *c > 0));
                s.sample_rate = s.sample_rate.or_else(|| Some(sr).filter(|r| *r > 0));
            }
            _ => {}
        }
    }

    let mut mp4v = None;
    if let Some((name, payload)) = w.entry
        && &name == b"mp4v"
    {
        mp4v = payload.get(78..).and_then(esds_video_codec);
    }
    s.codec = codec_override
        .or(mp4v)
        .map(str::to_owned)
        .or_else(|| fourcc.and_then(|f| fourcc_name(&f)).map(str::to_owned))
        .unwrap_or_else(|| {
            if fourcc_str.is_empty() {
                "unknown".to_owned()
            } else {
                fourcc_str
            }
        });

    // ---- timing tables: duration, fps, bit rate
    let mut duration = if w.timescale > 0 {
        w.duration as f64 / w.timescale as f64
    } else {
        0.0
    };
    let mut still = false;
    if let Some(t) = p
        && let Some(stts) = &t.stts
    {
        let scale = t
            .timescale
            .map(|ts| ts.0)
            .filter(|ts| *ts > 0)
            .or_else(|| Some(w.timescale).filter(|ts| *ts > 0));
        let count: u64 = stts.samples.iter().map(|x| u64::from(x.sample_count)).sum();
        let ticks: u64 = stts
            .samples
            .iter()
            .map(|x| u64::from(x.sample_count) * u64::from(x.sample_delta))
            .sum();
        if let Some(scale) = scale
            && ticks > 0
        {
            let secs = ticks as f64 / scale as f64;
            duration = secs;
            if kind == Some(StreamKind::Video) && count >= 2 {
                s.fps = Some((count as f64 / secs * 1000.0).round() / 1000.0);
            }
        }
        still = kind == Some(StreamKind::Video) && count <= 1;
        if let Some(stsz) = &t.stsz {
            let bytes: u64 = if stsz.sample_size != 0 {
                u64::from(stsz.sample_size) * count
            } else {
                stsz.sample_sizes.iter().map(|x| u64::from(*x)).sum()
            };
            s.bit_rate = rate(bytes, duration);
        }
    }
    if matches!(fourcc, Some(f) if matches!(&f, b"jpeg" | b"mjpa" | b"png "))
        || matches!(mp4v, Some("MJPEG" | "PNG"))
    {
        still = true;
    }
    Stream {
        info: s,
        duration,
        still,
    }
}

/// MPEG-4 Systems object type of an `mp4v` entry's `esds`, as a codec name.
fn esds_video_codec(config_boxes: &[u8]) -> Option<&'static str> {
    let esds = child(config_boxes, b"esds")?.get(4..)?; // skip version/flags
    // ES_Descriptor (0x03) -> ... -> DecoderConfigDescriptor (0x04) -> objectTypeIndication.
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
    Some(match dc.first()? {
        0x20 => "MPEG-4 Visual",
        0x21 => "H.264",
        0x60..=0x65 => "MPEG-2 Video",
        0x6A => "MPEG-1 Video",
        0x6C => "MJPEG",
        0x6D => "PNG",
        _ => return None,
    })
}

fn codec_type_name(c: CodecType) -> Option<&'static str> {
    Some(match c {
        CodecType::MP3 => "MP3",
        CodecType::AAC => "AAC",
        CodecType::FLAC => "FLAC",
        CodecType::Opus => "Opus",
        CodecType::H264 => "H.264",
        // `mp4v` is a grab bag (MPEG-4 part 2, MJPEG, MPEG-2...): see `esds_video_codec`.
        CodecType::AV1 => "AV1",
        CodecType::VP9 => "VP9",
        CodecType::VP8 => "VP8",
        CodecType::LPCM => "PCM",
        CodecType::ALAC => "ALAC",
        CodecType::H263 => "H.263",
        // Encrypted / unknown: the fourcc is more telling than a generic name.
        _ => return None,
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
    use std::{path::PathBuf, process::Command};

    fn have_ffmpeg() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn have_encoder(name: &str) -> bool {
        Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
            .is_ok_and(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .any(|l| l.split_whitespace().nth(1) == Some(name))
            })
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pornvault-info-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ff(args: &[&str]) {
        let st = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "ffmpeg {args:?} failed");
    }

    fn info_of(path: &Path) -> FileInfo {
        let tag = mp4ameta::Tag::read_from_path(path).unwrap();
        mp4(path, &tag).unwrap()
    }

    const V: &str = "testsrc2=size=320x180:rate=25:duration=2";
    const A: &str = "sine=frequency=440:sample_rate=48000:duration=2";

    #[test]
    fn h264_and_aac() {
        if !have_ffmpeg() || !have_encoder("libx264") {
            return;
        }
        let dir = scratch("h264");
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hevc_av1_vp9_are_described() {
        if !have_ffmpeg() {
            return;
        }
        let dir = scratch("modern");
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_audio_tracks_keep_order_and_language() {
        if !have_ffmpeg() || !have_encoder("libx264") {
            return;
        }
        let dir = scratch("twoaudio");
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ac3_and_opus_audio_names() {
        if !have_ffmpeg() {
            return;
        }
        let dir = scratch("audio-codecs");
        for (enc, name) in [
            ("ac3", "AC-3"),
            ("eac3", "E-AC-3"),
            ("libopus", "Opus"),
            ("flac", "FLAC"),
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cover_track_does_not_define_the_picture_size() {
        if !have_ffmpeg() || !have_encoder("libx264") {
            return;
        }
        let dir = scratch("cover");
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fragmented_and_moov_at_end_files_work() {
        if !have_ffmpeg() || !have_encoder("libx264") {
            return;
        }
        let dir = scratch("layouts");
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m4v_and_mov_brands() {
        assert_eq!(container_name("qt  "), "MOV");
        assert_eq!(container_name("M4V "), "M4V");
        assert_eq!(container_name("isom"), "MP4");
    }

    #[test]
    fn garbage_is_a_parse_error() {
        let dir = scratch("garbage");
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
        let _ = std::fs::remove_dir_all(&dir);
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
        assert_eq!(language(0x15c7).as_deref(), Some("eng"));
        assert_eq!(language(0x55c4), None); // und
    }
}
