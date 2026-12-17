//! Lazy thumbnail cache. A thumbnail is generated the first time it is
//! requested and then served from `CACHE_DIR/thumbs`. The cache key covers
//! path, mtime and size, so replacing a file invalidates its thumbnail.
//!
//! Videos get, in order of preference:
//! 1. the cover art embedded in the file (MP4/MOV `covr`, MKV cover
//!    attachment, anything ffmpeg exposes as an `attached_pic` stream), unless
//!    embedded thumbnails are switched off;
//! 2. a frame from the middle of the video;
//! 3. if that yields nothing, a frame from the very start.
//!
//! Every video thumbnail request also queues, in the background, an animated
//! WebP preview (`<hash>.webp`, see [`generate_animated`]): its first frame is a
//! still from the middle of the video, so a client can show that frame alone
//! as the static thumbnail and play the rest on hover.

use std::{
    collections::{BTreeMap, HashSet, hash_map::DefaultHasher},
    ffi::OsString,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, UNIX_EPOCH},
};

use image::ImageDecoder;
use tokio::{process::Command, sync::Semaphore};

use crate::library::Kind;

const THUMB_PX: u32 = 480;
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(30);
const FFPROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Bump when the way video thumbnails are chosen changes, so stale ones are
/// regenerated. (Photo thumbnails are unaffected and keep their cache keys.)
const VIDEO_CACHE_VERSION: u32 = 2;
/// Cache-key component for thumbnails made from a stored cover image.
const COVER_KEY_TAG: &str = "cover-v1";
/// Cache-key component for animated previews. Bump when [`Preview`] or the
/// encoding changes.
const ANIM_KEY_TAG: &str = "anim-v1";
/// Animated previews decode many short clips, so they get a longer budget.
const ANIM_TIMEOUT: Duration = Duration::from_secs(120);

/// How an animated preview samples the video. The defaults follow Stash's
/// scene previews (12 clips of 0.75 s, 12 fps), with 5% trimmed from each end
/// to skip intros, logos and credits.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Preview {
    clips: u32,
    clip_secs: f64,
    fps: u32,
    /// Fraction of the duration skipped at the start and at the end.
    trim: f64,
    /// libwebp `-quality` (0-100, lossy).
    quality: u32,
}

const PREVIEW: Preview = Preview {
    clips: 12,
    clip_secs: 0.75,
    fps: 12,
    trim: 0.05,
    quality: 70,
};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct Thumbs {
    dir: PathBuf,
    /// Bounds concurrent decodes/ffmpeg processes when a grid loads.
    permits: Semaphore,
    /// Prefer a cover image embedded in a video over a generated frame.
    embedded: bool,
    anim: Arc<Anim>,
}

/// Background generation of animated previews. Separate from `permits` so a
/// burst of previews never delays the static thumbnails of a grid.
struct Anim {
    permits: Semaphore,
    /// Output paths queued or being generated, so a grid that is reloaded
    /// doesn't start the same preview twice.
    pending: Mutex<HashSet<PathBuf>>,
}

impl Thumbs {
    pub fn new(dir: PathBuf, embedded: bool) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        tracing::debug!(path = %dir.display(), embedded, "thumbnail cache initialized");
        Ok(Self {
            dir,
            permits: Semaphore::new(4),
            embedded,
            anim: Arc::new(Anim {
                permits: Semaphore::new(2),
                pending: Mutex::new(HashSet::new()),
            }),
        })
    }

    #[cfg(test)]
    fn cache_path(&self, src: &Path, kind: Kind) -> Option<PathBuf> {
        Self::cache_path_for(&self.dir, self.embedded, src, kind, None, "jpg")
    }

    /// Where the animated preview of `src` is (or will be) cached. Its key
    /// ignores the embedded-cover setting: previews never use the cover.
    fn anim_path(dir: &Path, src: &Path) -> Option<PathBuf> {
        Self::cache_path_for(dir, false, src, Kind::Video, Some(ANIM_KEY_TAG), "webp")
    }

    /// The cached animated preview of a video, or `None` if it isn't ready
    /// yet; in that case its generation is queued (if it isn't already), so a
    /// later request finds it.
    pub async fn animated(&self, src: &Path) -> Option<PathBuf> {
        let (s, dir) = (src.to_owned(), self.dir.clone());
        let out = tokio::task::spawn_blocking(move || Self::anim_path(&dir, &s))
            .await
            .ok()??;
        let probe = out.clone();
        if tokio::task::spawn_blocking(move || probe.is_file())
            .await
            .ok()?
        {
            return Some(out);
        }
        self.queue_animated(src);
        None
    }

    /// Starts generating the animated preview of `src` in the background
    /// unless it is cached or already queued. Returns immediately.
    fn queue_animated(&self, src: &Path) {
        let (src, dir, anim) = (src.to_owned(), self.dir.clone(), Arc::clone(&self.anim));
        tokio::spawn(async move {
            let lookup = {
                let src = src.clone();
                tokio::task::spawn_blocking(move || {
                    let out = Self::anim_path(&dir, &src)?;
                    let exists = out.is_file();
                    Some((dir, out, exists))
                })
            };
            let Ok(Some((dir, out, false))) = lookup.await else {
                return;
            };
            if !anim
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(out.clone())
            {
                return;
            }
            if let Ok(_permit) = anim.permits.acquire().await {
                generate_animated(&src, &dir, &out).await;
            }
            anim.pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&out);
        });
    }

    /// `tag` distinguishes thumbnails that are made from something other than
    /// the file's own pixels (see `from_cover`). `None` keeps the original keys.
    fn cache_path_for(
        dir: &Path,
        embedded: bool,
        src: &Path,
        kind: Kind,
        tag: Option<&str>,
        ext: &str,
    ) -> Option<PathBuf> {
        let meta = std::fs::metadata(src).map_err(|e| {
            tracing::warn!(path = %src.display(), error = %e, "cannot read thumbnail source metadata");
        }).ok()?;
        let mtime = meta
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs();
        let mut h = DefaultHasher::new();
        src.hash(&mut h);
        mtime.hash(&mut h);
        meta.len().hash(&mut h);
        if let Some(tag) = tag {
            tag.hash(&mut h);
        } else if kind == Kind::Video {
            // Changing the strategy (or toggling embedded covers) must not
            // keep serving thumbnails made the old way.
            (VIDEO_CACHE_VERSION, embedded).hash(&mut h);
        }
        Some(dir.join(format!("{:016x}.{ext}", h.finish())))
    }

    /// Returns the cached thumbnail path, generating it if necessary.
    pub async fn get(&self, src: &Path, kind: Kind) -> Option<PathBuf> {
        self.get_impl(src, kind, None).await
    }

    /// Like `get`, but the thumbnail is made from the stored cover image
    /// `cover` (PNG, JPEG or WebP, static or animated: the first frame is
    /// used) instead of from the file's own frames. The cache key is derived
    /// from `src`'s path, mtime and size plus a distinct tag, so it never
    /// collides with `get`'s thumbnail and is invalidated whenever the file is
    /// rewritten (which is what editing a cover does).
    #[expect(clippy::wrong_self_convention)] // not a conversion; the name is the API
    pub async fn from_cover(&self, src: &Path, kind: Kind, cover: &[u8]) -> Option<PathBuf> {
        self.get_impl(src, kind, Some(cover)).await
    }

    async fn get_impl(&self, src: &Path, kind: Kind, cover: Option<&[u8]>) -> Option<PathBuf> {
        let source = src.to_owned();
        let dir = self.dir.clone();
        let embedded = self.embedded;
        let tag = cover.is_some().then_some(COVER_KEY_TAG);
        if kind == Kind::Video {
            self.queue_animated(src);
        }
        let out = tokio::task::spawn_blocking(move || {
            let out = Self::cache_path_for(&dir, embedded, &source, kind, tag, "jpg")?;
            let exists = out.is_file();
            Some((out, exists))
        })
        .await
        .ok()??;
        let (out, exists) = out;
        if exists {
            tracing::trace!(path = %src.display(), "thumbnail cache hit");
            return Some(out);
        }
        tracing::debug!(path = %src.display(), ?kind, "thumbnail cache miss");
        let _permit = self.permits.acquire().await.ok()?;
        let cached = out.clone();
        if tokio::task::spawn_blocking(move || cached.is_file())
            .await
            .ok()?
        {
            tracing::trace!(path = %src.display(), "thumbnail cache hit");
            return Some(out); // another request finished while we waited
        }

        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let stem = out.file_stem()?.to_string_lossy().into_owned();
        let tmp = self.dir.join(format!("{stem}.{n}.tmp.jpg"));

        let ok = match (kind, cover) {
            (_, Some(bytes)) => {
                let (bytes, t) = (bytes.to_vec(), tmp.clone());
                match tokio::task::spawn_blocking(move || cover_thumb(&bytes, &t)).await {
                    Ok(Ok(())) => true,
                    Ok(Err(e)) => {
                        tracing::warn!("cover thumbnail failed for {}: {e}", src.display());
                        false
                    }
                    Err(e) => {
                        tracing::error!(path = %src.display(), error = %e, "cover thumbnail worker failed");
                        false
                    }
                }
            }
            (Kind::Photo, None) => {
                let (s, t) = (src.to_owned(), tmp.clone());
                match tokio::task::spawn_blocking(move || photo_thumb(&s, &t)).await {
                    Ok(Ok(())) => true,
                    Ok(Err(e)) => {
                        tracing::warn!("thumbnail failed for {}: {e}", src.display());
                        false
                    }
                    Err(e) => {
                        tracing::error!(path = %src.display(), error = %e, "photo thumbnail worker failed");
                        false
                    }
                }
            }
            (Kind::Video, None) => video_thumb(src, &tmp, self.embedded).await,
        };

        if ok {
            match std::fs::rename(&tmp, &out) {
                Ok(()) => {
                    tracing::info!(path = %src.display(), ?kind, "thumbnail generated");
                    return Some(out);
                }
                Err(e) => {
                    tracing::error!(path = %out.display(), error = %e, "cannot publish thumbnail")
                }
            }
        }
        if let Err(e) = std::fs::remove_file(&tmp)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(path = %tmp.display(), error = %e, "cannot remove temporary thumbnail");
        }
        None
    }
}

fn photo_thumb(src: &Path, dst: &Path) -> image::ImageResult<()> {
    let mut decoder = image::ImageReader::open(src)?
        .with_guessed_format()?
        .into_decoder()?;
    let orientation = decoder.orientation()?; // honour EXIF rotation
    let mut img = image::DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    image::DynamicImage::ImageRgb8(img.thumbnail(THUMB_PX, THUMB_PX).into_rgb8())
        .save_with_format(dst, image::ImageFormat::Jpeg)
}

/// Thumbnail from encoded cover bytes (first frame of animated WebP).
fn cover_thumb(bytes: &[u8], dst: &Path) -> image::ImageResult<()> {
    let img = image::load_from_memory(bytes)?;
    // JPEG has no alpha channel; drop it.
    image::DynamicImage::ImageRgb8(img.thumbnail(THUMB_PX, THUMB_PX).into_rgb8())
        .save_with_format(dst, image::ImageFormat::Jpeg)
}

/// What `ffprobe` told us about a video.
#[derive(Debug, Default, PartialEq)]
struct Probe {
    /// Container duration in seconds, if known and positive.
    duration: Option<f64>,
    /// ffmpeg stream index of an embedded cover image (`attached_pic`).
    cover_stream: Option<u32>,
    /// ffmpeg stream index of the first real (non-cover) video stream.
    video_stream: Option<u32>,
}

/// Parses `ffprobe -of flat=s=_` output, e.g.
/// `streams_stream_1_disposition_attached_pic=1` / `format_duration="20.0"`.
fn parse_probe(out: &str) -> Probe {
    #[derive(Default)]
    struct Stream {
        index: Option<u32>,
        video: bool,
        attached_pic: bool,
    }

    let mut probe = Probe::default();
    let mut streams: BTreeMap<u32, Stream> = BTreeMap::new();
    for line in out.lines() {
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let val = val.trim().trim_matches('"');
        if key == "format_duration" {
            probe.duration = val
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
                "codec_type" => st.video = val == "video",
                "disposition_attached_pic" => st.attached_pic = val == "1",
                _ => {}
            }
        }
    }
    let first = |cover: bool| {
        streams
            .iter()
            .find(|(_, st)| st.video && st.attached_pic == cover)
            .map(|(n, st)| st.index.unwrap_or(*n))
    };
    probe.cover_stream = first(true);
    probe.video_stream = first(false);
    probe
}

/// One `ffprobe` call for duration and embedded-cover detection. A failure
/// (missing binary, timeout, unreadable file) just yields an empty `Probe`,
/// and the caller falls back to fixed seek offsets.
async fn probe(src: &Path) -> Probe {
    let run = Command::new("ffprobe")
        .args(["-v", "error"])
        .args([
            "-show_entries",
            "format=duration:stream=index,codec_type:stream_disposition=attached_pic",
        ])
        .args(["-of", "flat=s=_", "-i"])
        .arg(src)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(FFPROBE_TIMEOUT, run).await {
        Ok(Ok(out)) if out.status.success() => parse_probe(&String::from_utf8_lossy(&out.stdout)),
        Ok(Ok(out)) => {
            tracing::debug!(path = %src.display(), status = %out.status, "ffprobe failed; using fallback seeks");
            Probe::default()
        }
        Ok(Err(e)) => {
            tracing::warn!("could not run ffprobe ({e}); falling back to fixed seek offsets");
            Probe::default()
        }
        Err(_) => {
            tracing::warn!("ffprobe timed out on {}", src.display());
            Probe::default()
        }
    }
}

enum Run {
    /// ffmpeg exited cleanly and wrote a non-empty file.
    Done,
    /// ffmpeg ran but produced nothing (bad seek, undecodable stream, timeout).
    Failed,
    /// ffmpeg itself could not be started; retrying is pointless.
    NoFfmpeg,
}

/// Runs `ffmpeg -nostdin -y <input_args> -i src <output_args> dst`.
async fn ffmpeg(src: &Path, dst: &Path, input_args: &[&str], output_args: &[&str]) -> Run {
    let mut args: Vec<OsString> = input_args.iter().map(OsString::from).collect();
    args.extend([OsString::from("-i"), src.as_os_str().to_owned()]);
    args.extend(output_args.iter().map(OsString::from));
    run_ffmpeg(&args, src, dst, FFMPEG_TIMEOUT).await
}

/// Runs `ffmpeg -nostdin -v error -y <args> dst`. `src` is only for logs.
async fn run_ffmpeg(args: &[OsString], src: &Path, dst: &Path, timeout: Duration) -> Run {
    let run = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .arg(dst)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .status();
    match tokio::time::timeout(timeout, run).await {
        Ok(Ok(status)) => {
            let produced = std::fs::metadata(dst).map(|m| m.len() > 0).unwrap_or(false);
            if status.success() && produced {
                Run::Done
            } else {
                tracing::debug!(path = %src.display(), %status, produced, "ffmpeg did not produce a thumbnail");
                Run::Failed
            }
        }
        Ok(Err(e)) => {
            tracing::warn!("could not run ffmpeg ({e}); video thumbnails need ffmpeg on PATH");
            Run::NoFfmpeg
        }
        Err(_) => {
            tracing::warn!("ffmpeg timed out on {}", src.display());
            Run::Failed
        }
    }
}

/// Video thumbnail: embedded cover if allowed and present, else a frame from
/// the middle of the video, else (unknown duration, or the seek produced no
/// frame) a frame from the start.
async fn video_thumb(src: &Path, dst: &Path, use_embedded: bool) -> bool {
    let probe = probe(src).await;

    if use_embedded && let Some(idx) = probe.cover_stream {
        // Fit inside THUMB_PX x THUMB_PX without upscaling; covers are often portrait.
        let filter = format!(
            "scale=w='min({THUMB_PX},iw)':h='min({THUMB_PX},ih)':force_original_aspect_ratio=decrease"
        );
        let map = format!("0:{idx}");
        match ffmpeg(
            src,
            dst,
            &[],
            &["-map", &map, "-frames:v", "1", "-vf", &filter, "-q:v", "4"],
        )
        .await
        {
            Run::Done => {
                tracing::debug!(path = %src.display(), "thumbnail strategy succeeded");
                return true;
            }
            Run::NoFfmpeg => return false,
            Run::Failed => {
                tracing::warn!(
                    "embedded cover unusable in {}; generating a frame instead",
                    src.display()
                );
            }
        }
    }

    let scale = format!("scale={THUMB_PX}:-2");
    // `-ss` before `-i` seeks on the container index, so this is cheap even
    // for long files. Without a known duration, keep the old fixed offset.
    let mut seeks: Vec<String> = Vec::with_capacity(2);
    match probe.duration {
        Some(d) => seeks.push(format!("{:.3}", d / 2.0)),
        None => seeks.push("5".into()),
    }
    seeks.push("0".into());

    for seek in &seeks {
        match ffmpeg(
            src,
            dst,
            &["-ss", seek],
            &["-frames:v", "1", "-vf", &scale, "-q:v", "4"],
        )
        .await
        {
            Run::Done => {
                tracing::debug!(path = %src.display(), "thumbnail strategy succeeded");
                return true;
            }
            Run::NoFfmpeg => return false,
            Run::Failed => {}
        }
    }
    tracing::warn!(path = %src.display(), "all video thumbnail strategies failed");
    false
}

/// Which parts of a video an animated preview is made of.
#[derive(Debug, PartialEq)]
struct Plan {
    /// Seek offset of the single-frame poster shown first, i.e. the static
    /// thumbnail. `None` when the duration is unknown: the first clip's first
    /// frame is the poster then.
    poster: Option<f64>,
    /// `(start, length)` in seconds of each clip, in order.
    clips: Vec<(f64, f64)>,
}

/// Evenly spaced clips over the video minus `trim` at each end. A video too
/// short to hold every clip becomes one clip covering the trimmed span, and an
/// unknown duration becomes one clip from the start.
fn plan_preview(duration: Option<f64>, p: Preview) -> Plan {
    let total = f64::from(p.clips) * p.clip_secs;
    let Some(d) = duration else {
        return Plan {
            poster: None,
            clips: vec![(0.0, total)],
        };
    };
    let start = d * p.trim;
    let span = d - 2.0 * start;
    let clips = if span < total {
        vec![(start, span.max(p.clip_secs))]
    } else {
        let step = span / f64::from(p.clips);
        (0..p.clips)
            .map(|i| (start + f64::from(i) * step, p.clip_secs))
            .collect()
    };
    Plan {
        poster: Some(d / 2.0),
        clips,
    }
}

/// ffmpeg arguments (minus the output path) for `plan`: one input per clip,
/// each seeked with `-ss` before `-i` so only the clip is decoded, then
/// scaled, resampled to `p.fps` and concatenated into a looping lossy WebP.
fn preview_args(src: &Path, stream: Option<u32>, plan: &Plan, p: Preview) -> Vec<OsString> {
    let stream = stream.map_or_else(|| "v:0".to_owned(), |i| i.to_string());
    let chain = format!(
        "scale={THUMB_PX}:-2,setsar=1,fps={},format=yuv420p,setpts=PTS-STARTPTS",
        p.fps
    );
    let mut args: Vec<OsString> = Vec::new();
    let mut graph = String::new();
    let mut labels = String::new();
    let inputs = plan
        .poster
        .map(|t| (t, None))
        .into_iter()
        .chain(plan.clips.iter().map(|&(t, len)| (t, Some(len))));
    for (i, (start, len)) in inputs.enumerate() {
        args.extend(["-ss".into(), format!("{start:.3}").into()]);
        if let Some(len) = len {
            args.extend(["-t".into(), format!("{len:.3}").into()]);
        }
        args.extend(["-i".into(), src.as_os_str().to_owned()]);
        let one = if len.is_none() {
            "trim=end_frame=1,"
        } else {
            ""
        };
        graph.push_str(&format!("[{i}:{stream}]{one}{chain}[c{i}];"));
        labels.push_str(&format!("[c{i}]"));
    }
    let n = plan.clips.len() + usize::from(plan.poster.is_some());
    graph.push_str(&format!("{labels}concat=n={n}:v=1:a=0[out]"));
    let quality = p.quality.to_string();
    args.extend(
        [
            "-filter_complex",
            &graph,
            "-map",
            "[out]",
            "-an",
            "-c:v",
            "libwebp_anim",
            "-quality",
            &quality,
            "-compression_level",
            "4",
            "-loop",
            "0",
            "-f",
            "webp",
        ]
        .map(OsString::from),
    );
    args
}

/// Generates the animated preview of `src` at `out` (via a temp file and an
/// atomic rename). Falls back to one clip from the start if the planned clips
/// fail, e.g. on a broken index. Failures are logged, not cached.
async fn generate_animated(src: &Path, dir: &Path, out: &Path) -> bool {
    let probe = probe(src).await;
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let Some(stem) = out.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
        return false;
    };
    let tmp = dir.join(format!("{stem}.{n}.tmp.webp"));
    let mut plans = vec![plan_preview(probe.duration, PREVIEW)];
    if probe.duration.is_some() {
        plans.push(plan_preview(None, PREVIEW));
    }
    let mut ok = false;
    for plan in &plans {
        let args = preview_args(src, probe.video_stream, plan, PREVIEW);
        match run_ffmpeg(&args, src, &tmp, ANIM_TIMEOUT).await {
            Run::Done => {
                ok = true;
                break;
            }
            Run::NoFfmpeg => break,
            Run::Failed => {}
        }
    }
    if ok {
        match std::fs::rename(&tmp, out) {
            Ok(()) => {
                tracing::info!(path = %src.display(), "animated preview generated");
                return true;
            }
            Err(e) => {
                tracing::error!(path = %out.display(), error = %e, "cannot publish animated preview");
            }
        }
    } else {
        tracing::warn!(path = %src.display(), "animated preview failed");
    }
    if let Err(e) = std::fs::remove_file(&tmp)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(path = %tmp.display(), error = %e, "cannot remove temporary preview");
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const MULTI: &str = "streams_stream_0_index=0\n\
        streams_stream_0_codec_type=\"video\"\n\
        streams_stream_0_disposition_attached_pic=0\n\
        streams_stream_1_index=1\n\
        streams_stream_1_codec_type=\"audio\"\n\
        streams_stream_1_disposition_attached_pic=0\n\
        streams_stream_2_index=2\n\
        streams_stream_2_codec_type=\"video\"\n\
        streams_stream_2_disposition_attached_pic=1\n\
        format_duration=\"20.000000\"\n";

    #[test]
    fn parses_duration_and_cover() {
        assert_eq!(
            parse_probe(MULTI),
            Probe {
                duration: Some(20.0),
                cover_stream: Some(2),
                video_stream: Some(0),
            }
        );
    }

    #[test]
    fn no_cover_and_unknown_duration() {
        let out = "streams_stream_0_index=0\n\
            streams_stream_0_codec_type=\"video\"\n\
            streams_stream_0_disposition_attached_pic=0\n\
            format_duration=\"N/A\"\n";
        assert_eq!(
            parse_probe(out),
            Probe {
                video_stream: Some(0),
                ..Probe::default()
            }
        );
        assert_eq!(parse_probe(""), Probe::default());
    }

    #[test]
    fn attached_pic_must_be_video_and_duration_positive() {
        let out = "streams_stream_0_codec_type=\"attachment\"\n\
            streams_stream_0_disposition_attached_pic=1\n\
            format_duration=\"0.000000\"\n";
        assert_eq!(parse_probe(out), Probe::default());
    }

    #[test]
    fn preview_plan_spacing() {
        let p = plan_preview(Some(100.0), PREVIEW);
        assert_eq!(p.poster, Some(50.0));
        assert_eq!(p.clips.len(), 12);
        assert!((p.clips[0].0 - 5.0).abs() < 1e-9);
        assert!((p.clips[1].0 - 12.5).abs() < 1e-9);
        let (last, len) = p.clips[11];
        assert!(
            last + len <= 95.0 + 1e-9,
            "last clip ends in the trimmed tail"
        );

        // Too short for 12 separate clips: one clip over the trimmed span.
        let p = plan_preview(Some(5.0), PREVIEW);
        assert_eq!(p.clips.len(), 1);
        assert!((p.clips[0].0 - 0.25).abs() < 1e-9 && (p.clips[0].1 - 4.5).abs() < 1e-9);

        let p = plan_preview(None, PREVIEW);
        assert_eq!(p.poster, None);
        assert_eq!(p.clips, vec![(0.0, 9.0)]);
    }

    #[test]
    fn preview_args_shape() {
        let plan = plan_preview(Some(100.0), PREVIEW);
        let args: Vec<String> = preview_args(Path::new("a.mp4"), Some(1), &plan, PREVIEW)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert_eq!(args.iter().filter(|a| *a == "-i").count(), 13);
        assert_eq!(args.iter().filter(|a| *a == "-t").count(), 12);
        let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
        assert!(graph.starts_with("[0:1]trim=end_frame=1,"), "{graph}");
        assert!(graph.ends_with("concat=n=13:v=1:a=0[out]"), "{graph}");
    }

    /// Decoded frames with their display time in milliseconds.
    fn webp_frames(path: &Path) -> Vec<(image::RgbaImage, f64)> {
        use image::AnimationDecoder;
        let file = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        image::codecs::webp::WebPDecoder::new(file)
            .unwrap()
            .into_frames()
            .map(|f| {
                let f = f.unwrap();
                let (n, d) = f.delay().numer_denom_ms();
                (f.into_buffer(), f64::from(n) / f64::from(d))
            })
            .collect()
    }

    #[tokio::test]
    async fn animated_preview_starts_with_middle_frame() {
        if !have_ffmpeg() {
            return;
        }
        let dir = scratch("anim");
        let clip = make_clip(&dir);
        let out = dir.join("out.webp");
        assert!(generate_animated(&clip, &dir, &out).await);
        let frames = webp_frames(&out);
        // libwebp merges identical consecutive frames, so count time, not
        // frames: one poster frame + 12 clips of 0.75 s, each rounded up to whole
        // source frames (this clip is 10 fps).
        let total: f64 = frames.iter().map(|(_, ms)| ms).sum();
        assert!((8500.0..=11000.0).contains(&total), "{total} ms");
        let (first, _) = &frames[0];
        assert_eq!(first.width(), 480);
        let [r, g, b, _] = first.get_pixel(first.width() / 2, first.height() / 2).0;
        assert!(
            g > 200 && r < 60 && b < 60,
            "poster should be green, got {r},{g},{b}"
        );
        // The clips cover all three colours.
        let reds = frames
            .iter()
            .filter(|(f, _)| f.get_pixel(240, 100).0[0] > 200)
            .count();
        let blues = frames
            .iter()
            .filter(|(f, _)| f.get_pixel(240, 100).0[2] > 200)
            .count();
        assert!(reds > 0 && blues > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn video_thumbnail_request_queues_animated_preview() {
        if !have_ffmpeg() {
            return;
        }
        let dir = scratch("anim-queue");
        let clip = make_clip(&dir);
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();
        thumbs.get(&clip, Kind::Video).await.expect("thumbnail");
        let want = Thumbs::anim_path(&dir.join("cache"), &clip).unwrap();
        for _ in 0..600 {
            if want.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(want.is_file(), "animated preview was not generated");
        assert!(!webp_frames(&want).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- end-to-end, against real ffmpeg (skipped when it is not installed)

    fn have_ffmpeg() -> bool {
        ["ffmpeg", "ffprobe"].iter().all(|b| {
            std::process::Command::new(b)
                .arg("-version")
                .output()
                .is_ok_and(|o| o.status.success())
        })
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pornvault-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ff(args: &[&str]) {
        let st = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "ffmpeg {args:?} failed");
    }

    /// 20s clip: red 0-8s, green 8-12s, blue 12-20s. The middle (10s) is green;
    /// the start and the old 5s offset are both red.
    fn make_clip(dir: &Path) -> PathBuf {
        let out = dir.join("clip.mp4");
        let src = |c: &str, d: &str| format!("color=c={c}:s=160x90:r=10:d={d}");
        ff(&[
            "-f",
            "lavfi",
            "-i",
            &src("0xff0000", "8"),
            "-f",
            "lavfi",
            "-i",
            &src("0x00ff00", "4"),
            "-f",
            "lavfi",
            "-i",
            &src("0x0000ff", "8"),
            "-filter_complex",
            "concat=n=3:v=1:a=0",
            "-pix_fmt",
            "yuv420p",
            out.to_str().unwrap(),
        ]);
        out
    }

    /// Adds a 201x301 magenta cover (odd size on purpose) to `clip`.
    fn add_cover(dir: &Path, clip: &Path, ext: &str) -> PathBuf {
        let cover = dir.join("cover.png");
        // The `color` source rounds to even sizes, so crop from 202x302 to get a real 201x301.
        ff(&[
            "-f",
            "lavfi",
            "-i",
            "color=c=0xff00ff:s=202x302",
            "-frames:v",
            "1",
            "-vf",
            "format=rgb24,crop=201:301",
            cover.to_str().unwrap(),
        ]);
        let out = dir.join(format!("covered.{ext}"));
        let mut args = vec![
            "-i",
            clip.to_str().unwrap(),
            "-i",
            cover.to_str().unwrap(),
            "-map",
            "0",
            "-map",
            "1",
            "-c",
            "copy",
        ];
        if ext == "mp4" {
            args.extend(["-disposition:v:1", "attached_pic"]);
        } else {
            // MKV: ffmpeg's muxer handles image attachments itself.
            args = vec![
                "-i",
                clip.to_str().unwrap(),
                "-map",
                "0",
                "-c",
                "copy",
                "-attach",
                cover.to_str().unwrap(),
                "-metadata:s:t",
                "mimetype=image/png",
            ];
        }
        args.push(out.to_str().unwrap());
        ff(&args);
        out
    }

    fn centre_rgb(path: &Path) -> (image::RgbImage, [u8; 3]) {
        let img = image::open(path).unwrap().into_rgb8();
        let px = img.get_pixel(img.width() / 2, img.height() / 2).0;
        (img, px)
    }

    #[tokio::test]
    async fn video_thumbnail_comes_from_the_middle() {
        if !have_ffmpeg() {
            return;
        }
        let dir = scratch("mid");
        let clip = make_clip(&dir);
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();
        let out = thumbs.get(&clip, Kind::Video).await.expect("thumbnail");
        let (_, [r, g, b]) = centre_rgb(&out);
        assert!(
            g > 200 && r < 60 && b < 60,
            "expected green middle frame, got {r},{g},{b}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn embedded_cover_overrides_generated_frame() {
        if !have_ffmpeg() {
            return;
        }
        let dir = scratch("embedded");
        let clip = make_clip(&dir);
        for ext in ["mp4", "mkv"] {
            let covered = add_cover(&dir, &clip, ext);

            let on = Thumbs::new(dir.join(format!("cache-on-{ext}")), true).unwrap();
            let out = on.get(&covered, Kind::Video).await.expect("thumbnail");
            let (img, [r, g, b]) = centre_rgb(&out);
            assert!(
                r > 200 && b > 200 && g < 60,
                "{ext}: expected magenta cover, got {r},{g},{b}"
            );
            // 201x301 already fits in 480x480: not upscaled, aspect kept.
            assert_eq!((img.width(), img.height()), (201, 301), "{ext}");

            let off = Thumbs::new(dir.join(format!("cache-off-{ext}")), false).unwrap();
            let out = off.get(&covered, Kind::Video).await.expect("thumbnail");
            let (_, [r, g, b]) = centre_rgb(&out);
            assert!(
                g > 200 && r < 60 && b < 60,
                "{ext}: disabled -> expected green frame, got {r},{g},{b}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn from_cover_makes_a_distinct_jpeg_thumbnail() {
        let dir = scratch("cover");
        let f = dir.join("a.mp4");
        std::fs::write(&f, b"not a real video").unwrap();
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();

        let big = image::RgbaImage::from_pixel(1200, 800, image::Rgba([255, 0, 255, 255]));
        let mut png = std::io::Cursor::new(Vec::new());
        big.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let mut webp = std::io::Cursor::new(Vec::new());
        big.write_to(&mut webp, image::ImageFormat::WebP).unwrap();

        let a = thumbs
            .from_cover(&f, Kind::Video, png.get_ref())
            .await
            .expect("png cover thumbnail");
        assert_ne!(Some(a.clone()), thumbs.cache_path(&f, Kind::Video));
        assert_eq!(
            image::guess_format(&std::fs::read(&a).unwrap()).unwrap(),
            image::ImageFormat::Jpeg
        );
        let (img, [r, g, b]) = centre_rgb(&a);
        assert_eq!((img.width(), img.height()), (480, 320));
        assert!(r > 200 && b > 200 && g < 60, "got {r},{g},{b}");

        // Same file stamp -> same cache entry; WebP covers decode too.
        assert_eq!(
            thumbs.from_cover(&f, Kind::Video, webp.get_ref()).await,
            Some(a.clone())
        );
        let _ = std::fs::remove_file(&a);
        let b = thumbs
            .from_cover(&f, Kind::Video, webp.get_ref())
            .await
            .expect("webp cover thumbnail");
        let (img, _) = centre_rgb(&b);
        assert!(img.width() <= 480 && img.height() <= 480);

        // Garbage covers fail cleanly and leave no temp files behind.
        std::fs::write(&f, b"changed, so a new key").unwrap();
        assert!(thumbs.from_cover(&f, Kind::Video, b"junk").await.is_none());
        let stray = std::fs::read_dir(dir.join("cache"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains(".tmp.jpg"));
        assert!(!stray);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn toggling_embedded_changes_cache_key() {
        let dir = scratch("key");
        let f = dir.join("a.mp4");
        std::fs::write(&f, b"x").unwrap();
        let a = Thumbs::new(dir.join("c1"), true)
            .unwrap()
            .cache_path(&f, Kind::Video);
        let b = Thumbs::new(dir.join("c1"), false)
            .unwrap()
            .cache_path(&f, Kind::Video);
        assert_ne!(a, b);
        let pa = Thumbs::new(dir.join("c1"), true)
            .unwrap()
            .cache_path(&f, Kind::Photo);
        let pb = Thumbs::new(dir.join("c1"), false)
            .unwrap()
            .cache_path(&f, Kind::Photo);
        assert_eq!(pa, pb, "photo keys must not depend on the video setting");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
