//! End to end through real ffmpeg output: the pipeline the README describes.
//!
//! Clips are generated with ffmpeg's lavfi sources, encoded, then decoded
//! the way the app does it. The test skips without ffmpeg unless
//! `PORNVAULT_REQUIRE_FFMPEG` is set (CI sets it).

use std::path::Path;
use std::process::{Command, Stdio};

use mediasig::{
    AudioExtractor, ContainerStats, FRAME_BYTES, Family, Index, Signature, VisualExtractor,
};

fn have_ffmpeg() -> bool {
    let found = ["ffmpeg", "ffprobe"].iter().all(|tool| {
        Command::new(tool)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    });
    assert!(
        found || std::env::var_os("PORNVAULT_REQUIRE_FFMPEG").is_none(),
        "ffmpeg and ffprobe are required (PORNVAULT_REQUIRE_FFMPEG is set) but cannot be run"
    );
    if !found {
        eprintln!("skipping: ffmpeg/ffprobe not found");
    }
    found
}

fn run(cmd: &mut Command) -> Vec<u8> {
    let out = cmd.stderr(Stdio::inherit()).output().unwrap();
    assert!(out.status.success(), "{cmd:?} failed");
    out.stdout
}

/// Encodes `seconds` of `video` and `audio` (lavfi source descriptions).
fn make_clip(path: &Path, video: &str, audio: &str, seconds: u32) {
    run(Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg(video)
        .args(["-f", "lavfi", "-i"])
        .arg(audio)
        .args(["-c:v", "mpeg4", "-g", "25", "-c:a", "flac", "-t"])
        .arg(seconds.to_string())
        .arg(path));
}

/// The signature of a file, decoded exactly as the README says.
fn signature(path: &Path) -> Signature {
    let frames = run(Command::new("ffmpeg")
        .args(["-v", "error", "-skip_frame", "nokey", "-i"])
        .arg(path)
        .args([
            "-fps_mode",
            "passthrough",
            "-vf",
            "scale=64:40",
            "-pix_fmt",
            "rgb24",
            "-f",
            "rawvideo",
            "-",
        ]));
    let mut visual = VisualExtractor::new();
    for frame in frames.chunks(FRAME_BYTES) {
        visual.push_frame(frame).unwrap();
    }

    let pcm = run(Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-vn", "-ac", "1", "-ar", "16000", "-f", "f32le", "-"]));
    let mut audio = AudioExtractor::new();
    // Odd-sized reads, as from a pipe.
    for chunk in pcm.chunks(4093) {
        audio.push_le_bytes(chunk);
    }

    let mut container = ContainerStats::new();
    let info = String::from_utf8(run(Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,avg_frame_rate:format=duration",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)))
    .unwrap();
    let field = |k: &str| {
        info.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .unwrap()
            .to_owned()
    };
    let (num, den) = field("avg_frame_rate")
        .split_once('/')
        .map(|(a, b)| (a.parse::<f64>().unwrap(), b.parse::<f64>().unwrap()))
        .unwrap();
    container.geometry(
        field("width").parse().unwrap(),
        field("height").parse().unwrap(),
        num / den,
        field("duration").parse().unwrap(),
    );
    let packets = String::from_utf8(run(Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time,size,flags",
        ])
        .arg(path)))
    .unwrap();
    let (mut time, mut size) = (0.0, 0);
    for line in packets.lines() {
        if let Some(v) = line.strip_prefix("pts_time=") {
            time = v.parse().unwrap_or(0.0);
        } else if let Some(v) = line.strip_prefix("size=") {
            size = v.parse().unwrap();
        } else if let Some(v) = line.strip_prefix("flags=") {
            container.packet(size, v.starts_with('K'), time);
        }
    }

    let mut sig = Signature::EMPTY;
    sig.set_visual(&visual);
    sig.set_audio(&audio);
    sig.set_container(&container);
    assert!(visual.frames() >= 3, "{} keyframes", visual.frames());
    sig
}

#[test]
fn similar_clips_rank_first() {
    if !have_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let clips = [
        // Two encodes of the same content at different sizes.
        ("a", "testsrc2=size=320x180:rate=10", "sine=frequency=440"),
        (
            "a-large",
            "testsrc2=size=640x360:rate=10",
            "sine=frequency=440",
        ),
        (
            "b",
            "mandelbrot=size=320x180:rate=10",
            "anoisesrc=color=pink:amplitude=0.3",
        ),
        (
            "c",
            "life=size=320x180:rate=10:mold=10",
            "anoisesrc=color=brown:amplitude=0.5",
        ),
        ("d", "smptebars=size=320x180:rate=10", "sine=frequency=1000"),
        (
            "e",
            "cellauto=size=320x180:rate=10",
            "anoisesrc=color=white:amplitude=0.05",
        ),
    ];
    let sigs: Vec<Signature> = clips
        .iter()
        .map(|(name, video, audio)| {
            let path = dir.path().join(format!("{name}.mkv"));
            make_clip(&path, video, audio, 8);
            signature(&path)
        })
        .collect();
    for sig in &sigs {
        assert!(Family::ALL.iter().all(|&f| sig.has(f)), "{sig:?}");
    }
    let index: Index = sigs.iter().copied().collect();
    let mut best: Vec<(f32, u32)> = index
        .scores(&index.query(&sigs[0]))
        .enumerate()
        .filter_map(|(row, scores)| {
            (row != 0).then(|| (scores.visual.unwrap_or(0.0), row as u32))
        })
        .collect();
    best.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    assert_eq!(
        best[0].1, 1,
        "the re-encode of clip a should rank first: {best:?}"
    );
    assert!(
        best[0].0 > 0.6 && best[0].0 > best[1].0 + 0.3,
        "and clearly so: {best:?}"
    );
}
