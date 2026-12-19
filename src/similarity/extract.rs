//! Turning a file into a [`Signature`] with ffmpeg and ffprobe.
//!
//! A video costs two `ffprobe` calls and one `ffmpeg` call, and the file is
//! decoded once:
//!
//! 1. `ffprobe` lists the streams, the duration and the video geometry, and
//!    picks the first real video stream (not an embedded cover) and whether
//!    there is audio.
//! 2. `ffprobe` lists that stream's packets (time, size, keyframe flag) for
//!    the container family. Nothing is decoded.
//! 3. `ffmpeg` decodes keyframes only (`-skip_frame nokey`), keeps about one
//!    every [`SECONDS_PER_FRAME`] (between [`MIN_FRAMES`] and [`MAX_FRAMES`]
//!    over the whole video), scales them to 64×40 RGB into a small scratch
//!    file, and at the same time streams the whole audio track, mono 16 kHz
//!    `f32le`, through its stdout into the audio extractor.
//!
//! A photo is one frame and its geometry; it has no audio family.
//!
//! Every process is killed when its future is dropped or its time runs out.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use mediasig::{AudioExtractor, ContainerStats, FRAME_BYTES, Signature, VisualExtractor};
use tokio::{io::AsyncReadExt as _, process::Command};

use crate::library::Kind;

/// Aim for one sampled keyframe per this many seconds of video.
pub const SECONDS_PER_FRAME: f64 = 20.0;
/// Fewest frames sampled from a video (if it has that many keyframes).
pub const MIN_FRAMES: u32 = 32;
/// Most frames sampled from a video.
pub const MAX_FRAMES: u32 = 128;

/// ffprobe gets this long per call.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// ffmpeg gets this long per file. Generous: it decodes the whole audio track
/// of what may be a long film, at low priority.
const DECODE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Why a file has no signature.
#[derive(Debug)]
pub enum ExtractError {
    /// ffmpeg or ffprobe could not be started at all. Not the file's fault:
    /// the pass stops instead of marking every file as failed.
    NoTools(io::Error),
    /// The file vanished while it was being read.
    Gone,
    /// The file could not be decoded (or ffmpeg timed out on it).
    Failed(String),
}

impl std::fmt::Display for ExtractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExtractError::NoTools(e) => write!(f, "cannot run ffmpeg/ffprobe: {e}"),
            ExtractError::Gone => f.write_str("the file disappeared"),
            ExtractError::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for ExtractError {}

/// Where signatures come from. The real one is [`Ffmpeg`]; tests count calls.
pub trait Extractor: Send + Sync {
    fn extract<'a>(
        &'a self,
        path: &'a Path,
        kind: Kind,
    ) -> futures_util::future::BoxFuture<'a, Result<Signature, ExtractError>>;
}

/// Extraction with the ffmpeg and ffprobe binaries the thumbnails use.
#[derive(Debug)]
pub struct Ffmpeg {
    /// A directory of our own for the small per-file frame files.
    scratch: PathBuf,
}

impl Ffmpeg {
    /// Uses `scratch` (created if needed, emptied of anything a crash left
    /// behind) for frame files. Blocking.
    pub fn new(scratch: PathBuf) -> io::Result<Self> {
        match std::fs::remove_dir_all(&scratch) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        std::fs::create_dir_all(&scratch)?;
        Ok(Ffmpeg { scratch })
    }
}

impl Extractor for Ffmpeg {
    fn extract<'a>(
        &'a self,
        path: &'a Path,
        kind: Kind,
    ) -> futures_util::future::BoxFuture<'a, Result<Signature, ExtractError>> {
        Box::pin(async move {
            if !tokio::fs::try_exists(path).await.unwrap_or(false) {
                return Err(ExtractError::Gone);
            }
            let probe = parse_probe(&ffprobe(probe_args(path)).await?);
            let Some(video) = probe.video else {
                return Err(ExtractError::Failed("no video stream".into()));
            };
            let mut container = ContainerStats::new();
            let mut visual = VisualExtractor::new();
            let mut audio = AudioExtractor::new();
            let scratch = Scratch::new(&self.scratch);
            match kind {
                Kind::Photo => {
                    container.geometry(video.width, video.height, 0.0, 0.0);
                    decode(
                        path,
                        &photo_args(),
                        false,
                        false,
                        scratch.path(),
                        &mut audio,
                    )
                    .await?;
                }
                Kind::Video => {
                    container.geometry(
                        video.width,
                        video.height,
                        video.fps,
                        probe.duration.unwrap_or(0.0),
                    );
                    let packets = ffprobe(packet_args(path, video.index)).await?;
                    for (size, key, time) in parse_packets(&packets) {
                        container.packet(size, key, time);
                    }
                    let every = frame_interval(probe.duration.unwrap_or(0.0));
                    decode(
                        path,
                        &video_args(video.index, every),
                        true,
                        probe.audio,
                        scratch.path(),
                        &mut audio,
                    )
                    .await?;
                }
            }
            let frames = tokio::fs::read(scratch.path())
                .await
                .map_err(|e| ExtractError::Failed(format!("no frames: {e}")))?;
            for frame in frames.chunks_exact(FRAME_BYTES) {
                if let Ok(frame) = <&[u8; FRAME_BYTES]>::try_from(frame) {
                    visual.push(frame);
                }
            }
            if visual.frames() == 0 {
                return Err(ExtractError::Failed("ffmpeg produced no frames".into()));
            }
            let mut sig = Signature::EMPTY;
            sig.set_visual(&visual);
            sig.set_container(&container);
            sig.set_audio(&audio);
            Ok(sig)
        })
    }
}

/// Seconds between sampled keyframes for a video of `duration` seconds: one
/// per [`SECONDS_PER_FRAME`], at least [`MIN_FRAMES`] and at most
/// [`MAX_FRAMES`] in all. Zero (take every keyframe) if the duration is
/// unknown.
pub fn frame_interval(duration: f64) -> f64 {
    if !(duration.is_finite() && duration > 0.0) {
        return 0.0;
    }
    let wanted = (duration / SECONDS_PER_FRAME)
        .round()
        .clamp(f64::from(MIN_FRAMES), f64::from(MAX_FRAMES));
    duration / wanted
}

/// A scratch file for one extraction, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(dir: &Path) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Scratch(dir.join(format!("{n}.rgb")))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn probe_args(path: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "-v",
        "error",
        "-show_entries",
        "format=duration:stream=index,codec_type,width,height,avg_frame_rate:stream_disposition=attached_pic",
        "-of",
        "flat=s=_",
        "-i",
    ]
    .map(OsString::from)
    .into();
    args.push(path.into());
    args
}

fn packet_args(path: &Path, stream: u32) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-v", "error", "-select_streams"]
        .map(OsString::from)
        .into();
    args.push(stream.to_string().into());
    args.extend(
        [
            "-show_entries",
            "packet=pts_time,size,flags",
            "-of",
            "csv=p=0",
            "-i",
        ]
        .map(OsString::from),
    );
    args.push(path.into());
    args
}

/// Output options for a photo's frame.
fn photo_args() -> Vec<String> {
    ["-map", "0:v:0", "-frames:v", "1"].map(String::from).into()
}

/// Output options for a video's sampled keyframes from stream `index`, the
/// first keyframe in each `every`-second bucket.
fn video_args(index: u32, every: f64) -> Vec<String> {
    let mut args = vec!["-map".to_owned(), format!("0:{index}")];
    args.extend(["-fps_mode".into(), "passthrough".into()]);
    if every > 0.0 {
        args.push("-vf".into());
        args.push(format!(
            "select='isnan(prev_selected_t)+gt(floor(t/{every:.3})\\,floor(prev_selected_t/{every:.3}))',{SCALE}"
        ));
    } else {
        args.extend(["-vf".into(), SCALE.into()]);
    }
    args
}

const SCALE: &str = "scale=64:40:flags=area";

/// Runs ffprobe and returns its stdout.
async fn ffprobe(args: Vec<OsString>) -> Result<String, ExtractError> {
    let run = Command::new(&*crate::thumbs::FFPROBE)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(PROBE_TIMEOUT, run).await {
        Ok(Ok(out)) if out.status.success() => {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        }
        Ok(Ok(out)) => Err(ExtractError::Failed(format!(
            "ffprobe: {}",
            crate::thumbs::last_line(&out.stderr)
        ))),
        Ok(Err(e)) => Err(ExtractError::NoTools(e)),
        Err(_) => Err(ExtractError::Failed("ffprobe timed out".into())),
    }
}

/// Runs ffmpeg: frames (with `frame_args`, decoding only keyframes if
/// `keyframes`) into `frames` as raw 64×40 RGB, and, if `audio`, the first
/// audio track into `pcm` through stdout.
async fn decode(
    src: &Path,
    frame_args: &[String],
    keyframes: bool,
    audio: bool,
    frames: &Path,
    pcm: &mut AudioExtractor,
) -> Result<(), ExtractError> {
    let mut cmd = Command::new(&*crate::thumbs::FFMPEG);
    cmd.args(["-nostdin", "-v", "error", "-y"]);
    if keyframes {
        // Audio decoders ignore it.
        cmd.args(["-skip_frame", "nokey"]);
    }
    cmd.arg("-i").arg(src);
    cmd.args(frame_args)
        .args(["-pix_fmt", "rgb24", "-f", "rawvideo"])
        .arg(frames);
    if audio {
        cmd.args([
            "-map", "0:a:0", "-ac", "1", "-ar", "16000", "-f", "f32le", "pipe:1",
        ]);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(ExtractError::NoTools)?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let work = async {
        let read_err = async {
            let mut buf = Vec::new();
            if let Some(e) = stderr.as_mut() {
                let _ = e.read_to_end(&mut buf).await;
            }
            buf
        };
        let read_pcm = async {
            if let Some(out) = stdout.as_mut() {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match out.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => pcm.push_le_bytes(buf.get(..n).unwrap_or_default()),
                    }
                }
            }
        };
        let (err, ()) = tokio::join!(read_err, read_pcm);
        (child.wait().await, err)
    };
    match tokio::time::timeout(DECODE_TIMEOUT, work).await {
        Ok((Ok(status), _)) if status.success() => Ok(()),
        Ok((Ok(_), err)) => Err(ExtractError::Failed(format!(
            "ffmpeg: {}",
            crate::thumbs::last_line(&err)
        ))),
        Ok((Err(e), _)) => Err(ExtractError::Failed(format!("ffmpeg: {e}"))),
        Err(_) => Err(ExtractError::Failed("ffmpeg timed out".into())),
    }
}

/// What the first ffprobe call says.
#[derive(Debug, Default, PartialEq)]
struct Probe {
    duration: Option<f64>,
    video: Option<VideoStream>,
    audio: bool,
}

#[derive(Debug, Default, PartialEq)]
struct VideoStream {
    index: u32,
    width: u32,
    height: u32,
    fps: f64,
}

/// Parses `ffprobe -of flat=s=_` stream and format fields.
fn parse_probe(out: &str) -> Probe {
    #[derive(Default)]
    struct Stream {
        index: Option<u32>,
        kind: String,
        cover: bool,
        width: u32,
        height: u32,
        fps: f64,
    }
    let mut duration = None;
    let mut streams: BTreeMap<u32, Stream> = BTreeMap::new();
    for line in out.lines() {
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let val = val.trim().trim_matches('"');
        if key == "format_duration" {
            duration = val
                .parse::<f64>()
                .ok()
                .filter(|d| d.is_finite() && *d > 0.0);
        } else if let Some(rest) = key.strip_prefix("streams_stream_")
            && let Some((n, field)) = rest.split_once('_')
            && let Ok(n) = n.parse::<u32>()
        {
            let st = streams.entry(n).or_default();
            match field {
                "index" => st.index = val.parse().ok(),
                "codec_type" => st.kind = val.to_owned(),
                "disposition_attached_pic" => st.cover = val == "1",
                "width" => st.width = val.parse().unwrap_or(0),
                "height" => st.height = val.parse().unwrap_or(0),
                "avg_frame_rate" => st.fps = parse_rate(val),
                _ => {}
            }
        }
    }
    let video = streams
        .iter()
        .find(|(_, s)| s.kind == "video" && !s.cover && s.width > 0 && s.height > 0)
        .map(|(n, s)| VideoStream {
            index: s.index.unwrap_or(*n),
            width: s.width,
            height: s.height,
            fps: s.fps,
        });
    Probe {
        duration,
        video,
        audio: streams.values().any(|s| s.kind == "audio"),
    }
}

/// `"30000/1001"` → 29.97; anything unusable → 0.
fn parse_rate(s: &str) -> f64 {
    let rate = match s.split_once('/') {
        Some((n, d)) => match (n.parse::<f64>(), d.parse::<f64>()) {
            (Ok(n), Ok(d)) if d != 0.0 => n / d,
            _ => 0.0,
        },
        None => s.parse().unwrap_or(0.0),
    };
    if rate.is_finite() && rate > 0.0 {
        rate
    } else {
        0.0
    }
}

/// Parses `ffprobe -show_entries packet=pts_time,size,flags -of csv=p=0`
/// lines (`0.033333,25634,K__`) into (size, keyframe, seconds). A packet with
/// no time (`N/A`) keeps the previous one's.
fn parse_packets(out: &str) -> impl Iterator<Item = (u32, bool, f64)> + '_ {
    let mut last = 0.0;
    out.lines().filter_map(move |line| {
        let mut parts = line.split(',');
        let (time, size, flags) = (parts.next()?, parts.next()?, parts.next()?);
        if let Ok(t) = time.parse::<f64>()
            && t.is_finite()
        {
            last = t;
        }
        Some((size.parse().ok()?, flags.starts_with('K'), last))
    })
}

#[cfg(test)]
mod tests;
