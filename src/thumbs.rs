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

use std::{
    collections::{BTreeMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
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

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct Thumbs {
    dir: PathBuf,
    /// Bounds concurrent decodes/ffmpeg processes when a grid loads.
    permits: Semaphore,
    /// Prefer a cover image embedded in a video over a generated frame.
    embedded: bool,
}

impl Thumbs {
    pub fn new(dir: PathBuf, embedded: bool) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        tracing::debug!(path = %dir.display(), embedded, "thumbnail cache initialized");
        Ok(Self {
            dir,
            permits: Semaphore::new(4),
            embedded,
        })
    }

    #[cfg(test)]
    fn cache_path(&self, src: &Path, kind: Kind) -> Option<PathBuf> {
        Self::cache_path_for(&self.dir, self.embedded, src, kind, None)
    }

    /// `tag` distinguishes thumbnails that are made from something other than
    /// the file's own pixels (see `from_cover`). `None` keeps the original keys.
    fn cache_path_for(
        dir: &Path,
        embedded: bool,
        src: &Path,
        kind: Kind,
        tag: Option<&str>,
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
        Some(dir.join(format!("{:016x}.jpg", h.finish())))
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
        let out = tokio::task::spawn_blocking(move || {
            let out = Self::cache_path_for(&dir, embedded, &source, kind, tag)?;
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
    probe.cover_stream = streams
        .into_iter()
        .find(|(_, st)| st.video && st.attached_pic)
        .map(|(n, st)| st.index.unwrap_or(n));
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
    let run = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args(input_args)
        .arg("-i")
        .arg(src)
        .args(output_args)
        .arg(dst)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .status();
    match tokio::time::timeout(FFMPEG_TIMEOUT, run).await {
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
                cover_stream: Some(2)
            }
        );
    }

    #[test]
    fn no_cover_and_unknown_duration() {
        let out = "streams_stream_0_index=0\n\
            streams_stream_0_codec_type=\"video\"\n\
            streams_stream_0_disposition_attached_pic=0\n\
            format_duration=\"N/A\"\n";
        assert_eq!(parse_probe(out), Probe::default());
        assert_eq!(parse_probe(""), Probe::default());
    }

    #[test]
    fn attached_pic_must_be_video_and_duration_positive() {
        let out = "streams_stream_0_codec_type=\"attachment\"\n\
            streams_stream_0_disposition_attached_pic=1\n\
            format_duration=\"0.000000\"\n";
        assert_eq!(parse_probe(out), Probe::default());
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
            .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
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
