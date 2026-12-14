//! Lazy thumbnail cache. A thumbnail is generated the first time it is
//! requested and then served from `CACHE_DIR/thumbs`. The cache key covers
//! path, mtime and size, so replacing a file invalidates its thumbnail.

use std::{
    collections::hash_map::DefaultHasher,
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

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct Thumbs {
    dir: PathBuf,
    /// Bounds concurrent decodes/ffmpeg processes when a grid loads.
    permits: Semaphore,
}

impl Thumbs {
    pub fn new(dir: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir, permits: Semaphore::new(4) })
    }

    fn cache_path(&self, src: &Path) -> Option<PathBuf> {
        let meta = std::fs::metadata(src).ok()?;
        let mtime = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs();
        let mut h = DefaultHasher::new();
        src.hash(&mut h);
        mtime.hash(&mut h);
        meta.len().hash(&mut h);
        Some(self.dir.join(format!("{:016x}.jpg", h.finish())))
    }

    /// Returns the cached thumbnail path, generating it if necessary.
    pub async fn get(&self, src: &Path, kind: Kind) -> Option<PathBuf> {
        let out = self.cache_path(src)?;
        if out.is_file() {
            return Some(out);
        }
        let _permit = self.permits.acquire().await.ok()?;
        if out.is_file() {
            return Some(out); // another request finished while we waited
        }

        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let stem = out.file_stem()?.to_string_lossy().into_owned();
        let tmp = self.dir.join(format!("{stem}.{n}.tmp.jpg"));

        let ok = match kind {
            Kind::Photo => {
                let (s, t) = (src.to_owned(), tmp.clone());
                match tokio::task::spawn_blocking(move || photo_thumb(&s, &t)).await {
                    Ok(Ok(())) => true,
                    Ok(Err(e)) => {
                        tracing::warn!("thumbnail failed for {}: {e}", src.display());
                        false
                    }
                    Err(_) => false,
                }
            }
            Kind::Video => video_thumb(src, &tmp).await,
        };

        if ok && std::fs::rename(&tmp, &out).is_ok() {
            Some(out)
        } else {
            let _ = std::fs::remove_file(&tmp);
            None
        }
    }
}

fn photo_thumb(src: &Path, dst: &Path) -> image::ImageResult<()> {
    let mut decoder = image::ImageReader::open(src)?.with_guessed_format()?.into_decoder()?;
    let orientation = decoder.orientation()?; // honour EXIF rotation
    let mut img = image::DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    image::DynamicImage::ImageRgb8(img.thumbnail(THUMB_PX, THUMB_PX).into_rgb8())
        .save_with_format(dst, image::ImageFormat::Jpeg)
}

/// Grabs a frame 5s in; clips shorter than that produce no frame, so retry
/// from the very start.
async fn video_thumb(src: &Path, dst: &Path) -> bool {
    let scale = format!("scale={THUMB_PX}:-2");
    for seek in ["5", "0"] {
        let run = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y", "-ss", seek, "-i"])
            .arg(src)
            .args(["-frames:v", "1", "-vf", scale.as_str(), "-q:v", "4"])
            .arg(dst)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .status();
        match tokio::time::timeout(FFMPEG_TIMEOUT, run).await {
            Ok(Ok(status)) => {
                let produced = std::fs::metadata(dst).map(|m| m.len() > 0).unwrap_or(false);
                if status.success() && produced {
                    return true;
                }
            }
            Ok(Err(e)) => {
                tracing::warn!("could not run ffmpeg ({e}); video thumbnails need ffmpeg on PATH");
                return false;
            }
            Err(_) => tracing::warn!("ffmpeg timed out on {}", src.display()),
        }
    }
    false
}
