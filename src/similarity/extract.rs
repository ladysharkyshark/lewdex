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
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use mediasig::{AudioExtractor, ContainerStats, FRAME_BYTES, Signature, VisualExtractor};

use crate::{
    ffmpeg::{self, FFMPEG, FFPROBE, RunError},
    library::Kind,
};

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
    /// Uses `scratch` (created if needed) for frame files; what a crash
    /// leaves there goes with the startup sweep. Blocking.
    pub fn new(scratch: PathBuf) -> io::Result<Self> {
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
            let probe = ffmpeg::probe(path, PROBE_TIMEOUT)
                .await
                .map_err(|e| failed("ffprobe", e))?;
            let Some(video) = probe.video else {
                return Err(ExtractError::Failed("no video stream".into()));
            };
            let mut container = ContainerStats::new();
            let mut visual = VisualExtractor::new();
            let mut audio = AudioExtractor::new();
            // Removed when dropped. Failing to make one is not the file's
            // fault either, so it stops the pass like missing tools.
            let scratch =
                vaultfile::scratch(&self.scratch, ".rgb").map_err(ExtractError::NoTools)?;
            match kind {
                Kind::Photo => {
                    container.geometry(video.width, video.height, 0.0, 0.0);
                    decode(path, &photo_args(), false, false, &scratch, &mut audio).await?;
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
                        &scratch,
                        &mut audio,
                    )
                    .await?;
                }
            }
            let frames = tokio::fs::read(&scratch)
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
    let mut out = Vec::new();
    ffmpeg::run(&FFPROBE, args, None, PROBE_TIMEOUT, |b| {
        out.extend_from_slice(b)
    })
    .await
    .map_err(|e| failed("ffprobe", e))?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Missing tools stop the pass; anything else is the file's failure.
fn failed(tool: &str, e: RunError) -> ExtractError {
    match e {
        RunError::Start(e) => ExtractError::NoTools(e),
        e => ExtractError::Failed(format!("{tool}: {e}")),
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
    let mut args: Vec<&OsStr> = ["-nostdin", "-v", "error", "-y"].map(OsStr::new).into();
    if keyframes {
        // Audio decoders ignore it.
        args.extend(["-skip_frame", "nokey"].map(OsStr::new));
    }
    args.extend([OsStr::new("-i"), src.as_os_str()]);
    args.extend(frame_args.iter().map(OsStr::new));
    args.extend(["-pix_fmt", "rgb24", "-f", "rawvideo"].map(OsStr::new));
    args.push(frames.as_os_str());
    if audio {
        args.extend(
            [
                "-map", "0:a:0", "-ac", "1", "-ar", "16000", "-f", "f32le", "pipe:1",
            ]
            .map(OsStr::new),
        );
    }
    ffmpeg::run(&FFMPEG, args, frames.parent(), DECODE_TIMEOUT, |b| {
        pcm.push_le_bytes(b)
    })
    .await
    .map_err(|e| failed("ffmpeg", e))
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
