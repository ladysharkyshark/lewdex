//! Lazy thumbnail cache. A thumbnail is generated the first time it is
//! requested and then served from `CACHE_DIR/thumbs`. The cache key covers
//! path, mtime and size, so replacing a file invalidates its thumbnails.
//!
//! Two variants exist:
//!
//! - [`Variant::Still`], a JPEG: photos (decoded with `image`, except AVIF,
//!   which goes through ffmpeg), and the poster of the video player.
//!   For videos it is, in order of preference, a cover image passed in by the
//!   caller (one set through the editor), the cover art embedded in the file
//!   (MP4/MOV `covr`, MKV cover attachment, anything ffmpeg exposes as an
//!   `attached_pic` stream) unless embedded thumbnails are switched off, a
//!   frame from the middle, or a frame from the very start.
//! - [`Variant::Animated`], videos only: the grid's hover preview, an
//!   animated WebP cropped to the grid's 16:10 cards, made of evenly spaced
//!   clips. The grid shows the still first and plays this over it once it
//!   has arrived, so it carries no cover of its own: stills and covers never
//!   change it. An animated preview stored in the file (embedded through the
//!   editor) is the preview: it is copied out of the file as it is.
//!
//! Editing a file changes its stamp, so its thumbnails get new keys. Two
//! things keep that from costing a regeneration or a blank card:
//!
//! - [`Thumbs::carry_over`]: an edit made here rewrites metadata only, never
//!   the video's pictures, so its thumbnails are moved to the new keys. If the
//!   cover changed, only those made without any cover are.
//! - [`Thumbs::stale`]: every thumbnail made is also linked under a key
//!   without the stamp, the file's latest thumbnail of that variant. When the
//!   current one is missing, that is served while the new one is made.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsString,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use image::ImageDecoder;
use tokio::{process::Command, sync::watch};

use crate::{
    cachekey::Key,
    clock::SystemClock,
    janitor::{self, Swept},
    library::{FileEntry, Kind},
    meta::{
        cover::{sniff_mime, webp_is_animated},
        model::Stamp,
    },
    slots::{Permit, Priority, Slots},
    tasks::thumbs::ThumbQueue,
};

/// Default bound of a still thumbnail; see [`Sizes::still`].
const THUMB_PX: u32 = 480;
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(30);
const FFPROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Bump when the way video thumbnails are chosen changes, so stale ones are
/// regenerated. (Photo thumbnails are unaffected and keep their cache keys.)
const VIDEO_CACHE_VERSION: u32 = 2;
/// Cache-key component for thumbnails made from a stored cover image.
const COVER_KEY_TAG: &str = "cover-v1";
/// Cache-key component for animated previews. Bump when [`PREVIEW`] or the
/// encoding changes. (The size is keyed separately; see [`Sizes`].)
const ANIM_KEY_TAG: &str = "anim-v3";
/// Animated previews decode many short clips, so they get a longer budget.
const ANIM_TIMEOUT: Duration = Duration::from_secs(120);

/// How an animated preview samples the video. Clip count, length and rate
/// follow Stash's scene previews (12 clips of 0.75 s, 12 fps); 5% is trimmed
/// from each end to skip intros, logos and credits.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Preview {
    /// Every frame is scaled to fill and centre-cropped to this size. 16:10,
    /// the aspect ratio of `.thumb` in `static/style.css`.
    width: u32,
    height: u32,
    clips: u32,
    clip_secs: f64,
    fps: u32,
    /// Fraction of the duration skipped at the start and at the end.
    trim: f64,
    /// libwebp `-quality` (0-100, lossy).
    quality: u32,
}

const PREVIEW: Preview = Preview {
    width: 480,
    height: 300,
    clips: 12,
    clip_secs: 0.75,
    fps: 12,
    trim: 0.05,
    quality: 70,
};

/// How large generated thumbnails are made, from `THUMB_SIZE` and
/// `PREVIEW_SIZE`. A size other than the default is part of the cache key, so
/// changing it regenerates thumbnails as they are next wanted (and the
/// janitor prunes the old ones), while the defaults keep the keys they always
/// had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sizes {
    /// Stills: photos and covers fit within `still` x `still`, without
    /// upscaling; frames taken from a video are scaled to `still` wide.
    pub still: u32,
    /// Animated previews: every frame is scaled to fill and centre-cropped
    /// to `(width, height)`. Both even, as the preview is encoded as 4:2:0.
    pub preview: (u32, u32),
}

impl Default for Sizes {
    fn default() -> Self {
        Sizes {
            still: THUMB_PX,
            preview: (PREVIEW.width, PREVIEW.height),
        }
    }
}

/// Smallest and largest edge accepted from the environment.
const MIN_EDGE: u32 = 16;
const MAX_EDGE: u32 = 4096;

impl Sizes {
    /// `THUMB_SIZE` and `PREVIEW_SIZE` over the defaults; an unset variable
    /// keeps its default, an invalid one keeps it with a warning.
    pub fn from_env() -> Sizes {
        let mut sizes = Sizes::default();
        if let Ok(v) = std::env::var("THUMB_SIZE") {
            match parse_edge(&v) {
                Some(n) => sizes.still = n,
                None => tracing::warn!(
                    var = "THUMB_SIZE",
                    value = %v,
                    default = sizes.still,
                    "ignoring invalid size: want a whole number of pixels from {MIN_EDGE} to {MAX_EDGE}"
                ),
            }
        }
        if let Ok(v) = std::env::var("PREVIEW_SIZE") {
            match parse_preview(&v) {
                Some(wh) => sizes.preview = wh,
                None => tracing::warn!(
                    var = "PREVIEW_SIZE",
                    value = %v,
                    default = %format_args!("{}x{}", sizes.preview.0, sizes.preview.1),
                    "ignoring invalid size: want WIDTHxHEIGHT (or WIDTH for 16:10), even, from {MIN_EDGE} to {MAX_EDGE}"
                ),
            }
        }
        sizes
    }

    fn preview(self) -> Preview {
        let (width, height) = self.preview;
        Preview {
            width,
            height,
            ..PREVIEW
        }
    }
}

/// One edge in pixels, within [`MIN_EDGE`]..=[`MAX_EDGE`].
fn parse_edge(s: &str) -> Option<u32> {
    s.trim()
        .parse()
        .ok()
        .filter(|n| (MIN_EDGE..=MAX_EDGE).contains(n))
}

/// `WIDTHxHEIGHT`, or a bare `WIDTH` for the grid's 16:10 (height rounded to
/// even). Both must be even.
fn parse_preview(s: &str) -> Option<(u32, u32)> {
    let s = s.trim().to_ascii_lowercase();
    let (w, h) = match s.split_once('x') {
        Some((w, h)) => (parse_edge(w)?, parse_edge(h)?),
        None => {
            let w = parse_edge(&s)?;
            // Nearest even height to w * 10 / 16.
            let h = (w * 5 + 8) / 16 * 2;
            (w, parse_edge(&h.to_string())?)
        }
    };
    (w % 2 == 0 && h % 2 == 0).then_some((w, h))
}

/// Encoder options of JPEG stills.
const JPEG_ARGS: [&str; 2] = ["-q:v", "4"];

/// Encoder options of a WebP still, at the quality covers are transcoded at
/// ([`crate::meta::cover::WEBP_QUALITY`]; a test keeps them equal).
const WEBP_STILL_ARGS: [&str; 6] = ["-c:v", "libwebp", "-quality", "88", "-f", "webp"];

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Variant {
    /// JPEG fitted within [`Sizes::still`] (480x480 by default).
    Still,
    /// Animated WebP, videos only; see the module docs.
    Animated,
}

/// Fetches the bytes of a stored cover, only once a thumbnail has to be made
/// from it: reading a cover means parsing the container, which a cache hit
/// should not pay for.
pub type CoverLoader =
    Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = Option<Vec<u8>>> + Send>> + Send>;

/// A [`CoverLoader`] for thumbnails made without a stored cover.
pub fn no_cover() -> CoverLoader {
    Box::new(|| Box::pin(async { None }))
}

/// What the cache holds for one thumbnail; see [`Thumbs::lookup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// Made: serve this file.
    Hit(PathBuf),
    /// Making it failed recently (or there is nothing to make); not retried yet.
    Failed,
    /// Not made yet. `latest` is the last thumbnail made of the file in this
    /// variant, if any: what to show while the current one is made.
    Miss { latest: Option<PathBuf> },
}

/// One generation job, shared by everyone waiting for it.
struct Job {
    /// `None` until the job ends.
    result: watch::Sender<Option<Option<PathBuf>>>,
    /// Whether anyone waiting for it is viewing it. Rises when someone
    /// viewing joins a background job, which then queues as viewed.
    viewing: watch::Sender<bool>,
}

pub struct Thumbs {
    shared: Arc<Shared>,
}

/// Everything a generation job needs once it runs detached from the request
/// that started it.
struct Shared {
    dir: PathBuf,
    /// Bound concurrent decodes and ffmpeg processes when a grid loads.
    /// Stills (one frame, or one image decode) and animated previews (many
    /// short clips, up to [`ANIM_TIMEOUT`]) queue separately, so a page of
    /// previews never holds up the cheap stills. In each, what someone is
    /// viewing goes before background work.
    stills: Arc<Slots>,
    previews: Slots,
    /// How many permits each of them has.
    slots: (usize, usize),
    /// Prefer a cover image embedded in a video over a generated frame.
    embedded: bool,
    sizes: Sizes,
    /// What the status panel shows about generation.
    queue: Arc<ThumbQueue>,
    /// Thumbnails being made in the background while a stale one is served.
    refreshing: Mutex<HashSet<(PathBuf, Variant)>>,
    /// Generation jobs by output file. A request that finds its thumbnail
    /// already being made waits for that job instead of starting another.
    jobs: Mutex<HashMap<PathBuf, Arc<Job>>>,
}

/// Held by a background refresh; see [`Thumbs::refresh`].
pub struct Refresh {
    shared: Arc<Shared>,
    key: (PathBuf, Variant),
}

impl Drop for Refresh {
    fn drop(&mut self) {
        lock(&self.shared.refreshing).remove(&self.key);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Which thumbnail of which file, as one generation job sees it.
#[derive(Clone, Debug)]
struct Spec {
    src: PathBuf,
    stamp: Stamp,
    kind: Kind,
    variant: Variant,
    /// Whether an embedded cover may be used (off for covers made to embed).
    embedded: bool,
    has_cover: bool,
}

impl Spec {
    fn out(&self, dir: &Path, sizes: Sizes) -> PathBuf {
        dir.join(file_name(
            &self.src,
            self.stamp,
            self.kind,
            self.variant,
            self.has_cover,
            self.embedded,
            sizes,
        ))
    }
}

/// Concurrent generation jobs: stills by the machine's parallelism,
/// previews by half of it (each runs a dozen decoders).
pub fn default_jobs() -> (usize, usize) {
    let n = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    (n, (n / 2).max(1))
}

impl Thumbs {
    #[cfg(test)]
    pub fn new(dir: PathBuf, embedded: bool) -> std::io::Result<Self> {
        let (stills, previews) = default_jobs();
        Self::with_jobs(dir, embedded, stills, previews, Sizes::default())
    }

    /// [`Thumbs::new`] with explicit limits on concurrent still and animated
    /// preview jobs (at least one each), making thumbnails at `sizes`.
    pub fn with_jobs(
        dir: PathBuf,
        embedded: bool,
        stills: usize,
        previews: usize,
        sizes: Sizes,
    ) -> std::io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        let (stills, previews) = (stills.max(1), previews.max(1));
        tracing::info!(
            path = %dir.display(),
            embedded,
            stills,
            previews,
            still_size = sizes.still,
            preview_size = %format_args!("{}x{}", sizes.preview.0, sizes.preview.1),
            "thumbnail cache initialized"
        );
        Ok(Self {
            shared: Arc::new(Shared {
                dir,
                stills: Arc::new(Slots::new(stills)),
                previews: Slots::new(previews),
                slots: (stills, previews),
                embedded,
                sizes,
                queue: Arc::new(ThumbQueue::new(Arc::new(SystemClock))),
                refreshing: Mutex::new(HashSet::new()),
                jobs: Mutex::new(HashMap::new()),
            }),
        })
    }

    /// Claims the background refresh of `src`'s `variant`; `None` if one is
    /// already running. Dropping the claim releases it.
    pub fn refresh(&self, src: &Path, variant: Variant) -> Option<Refresh> {
        let key = (src.to_owned(), variant);
        lock(&self.shared.refreshing)
            .insert(key.clone())
            .then(|| Refresh {
                shared: Arc::clone(&self.shared),
                key,
            })
    }

    /// What the cache holds for `src`'s `variant` as it is at `stamp`, with a
    /// stored cover if `has_cover`. Blocking: a few `stat`s.
    pub fn lookup(
        &self,
        src: &Path,
        stamp: Stamp,
        kind: Kind,
        variant: Variant,
        has_cover: bool,
    ) -> Lookup {
        if variant == Variant::Animated && kind != Kind::Video {
            return Lookup::Failed;
        }
        let spec = Spec {
            src: src.to_owned(),
            stamp,
            kind,
            variant,
            embedded: self.shared.embedded,
            has_cover,
        };
        let out = spec.out(&self.shared.dir, self.shared.sizes);
        match Cached::of(&out) {
            Cached::Hit => Lookup::Hit(out),
            Cached::Failed => Lookup::Failed,
            Cached::Miss => {
                let latest = self
                    .shared
                    .dir
                    .join(latest_name(src, variant, self.shared.embedded));
                Lookup::Miss {
                    latest: latest.is_file().then_some(latest),
                }
            }
        }
    }

    /// The last thumbnail made for `src`'s `variant`, if the current one (for
    /// `has_cover`) has not been made yet and has not failed recently.
    #[cfg(test)]
    pub async fn stale(
        &self,
        src: &Path,
        kind: Kind,
        variant: Variant,
        has_cover: bool,
    ) -> Option<PathBuf> {
        let stamp = stamp_of(src).await?;
        match self.lookup(src, stamp, kind, variant, has_cover) {
            Lookup::Miss { latest } => latest,
            Lookup::Hit(_) | Lookup::Failed => None,
        }
    }

    /// Moves `video`'s thumbnails from `before` to `after`, after an edit
    /// that rewrote its metadata but not its pictures. With `same_cover`
    /// false (the cover was set or removed) only those that use no cover,
    /// stored or embedded, still apply. Blocking.
    pub fn carry_over(&self, video: &Path, before: Stamp, after: Stamp, same_cover: bool) {
        if before == after {
            return;
        }
        let (embedded, sizes) = (self.shared.embedded, self.shared.sizes);
        let mut names = vec![(Variant::Animated, false, false)];
        if same_cover {
            names.extend([
                (Variant::Still, false, embedded),
                (Variant::Still, true, embedded),
                (Variant::Animated, false, embedded),
                (Variant::Animated, true, embedded),
            ]);
        } else if !embedded {
            names.push((Variant::Still, false, false));
        }
        let mut moved = 0;
        for (variant, cover, embedded) in names {
            let name =
                |stamp| file_name(video, stamp, Kind::Video, variant, cover, embedded, sizes);
            let dir = &self.shared.dir;
            let (from, to) = (dir.join(name(before)), dir.join(name(after)));
            if from == to || !from.is_file() || to.exists() {
                continue;
            }
            match std::fs::rename(&from, &to) {
                Ok(()) => moved += 1,
                Err(e) => {
                    tracing::debug!(path = %from.display(), error = %e, "cannot carry a thumbnail over");
                }
            }
        }
        tracing::debug!(path = %video.display(), moved, same_cover, "thumbnails carried over an edit");
    }

    /// How many still and animated preview jobs run at once.
    pub fn slots(&self) -> (usize, usize) {
        self.shared.slots
    }

    /// The still-thumbnail slots, which other ffmpeg work (the similarity
    /// features pass) shares at background priority so that whatever is on
    /// screen always goes first.
    pub fn still_slots(&self) -> Arc<Slots> {
        Arc::clone(&self.shared.stills)
    }

    /// The generation queue, for the status panel.
    pub fn queue(&self) -> Arc<ThumbQueue> {
        Arc::clone(&self.shared.queue)
    }

    #[cfg(test)]
    /// Cache file for `src`.
    fn cache_path(&self, src: &Path, kind: Kind, variant: Variant, cover: bool) -> Option<PathBuf> {
        let stamp = Stamp::of(&std::fs::metadata(src).ok()?)?;
        Some(self.shared.dir.join(file_name(
            src,
            stamp,
            kind,
            variant,
            cover,
            self.shared.embedded,
            self.shared.sizes,
        )))
    }

    /// Deletes every cache file that none of `files` maps to (see
    /// [`crate::janitor`]), expired failure markers, and abandoned temp files.
    pub fn prune(&self, files: &[(PathBuf, FileEntry)]) -> Swept {
        let (embedded, sizes) = (self.shared.embedded, self.shared.sizes);
        let mut current = HashSet::new();
        for (path, f) in files {
            let Some(stamp) = f.stamp else { continue };
            let mut add = |variant, cover| {
                current.insert(file_name(
                    path, stamp, f.kind, variant, cover, embedded, sizes,
                ));
            };
            add(Variant::Still, false);
            if f.kind == Kind::Video {
                // A stored cover may or may not exist; keeping both costs nothing.
                add(Variant::Still, true);
                add(Variant::Animated, false);
                add(Variant::Animated, true);
            }
            // What is shown while the current ones are made.
            current.insert(latest_name(path, Variant::Still, embedded));
            if f.kind == Kind::Video {
                current.insert(latest_name(path, Variant::Animated, embedded));
                current.insert(latest_name(path, Variant::Animated, false));
            }
        }
        janitor::sweep_dir(&self.shared.dir, |name, age| {
            if name.contains(".tmp.") {
                return age > janitor::TEMP_GRACE;
            }
            match name.strip_suffix(".failed") {
                Some(base) if current.contains(base) => age > FAILURE_TTL,
                Some(_) => age > janitor::ORPHAN_GRACE.min(FAILURE_TTL),
                None if current.contains(name) => false,
                None => age > janitor::ORPHAN_GRACE,
            }
        })
    }

    /// [`Thumbs::make`] for a file as it is on disk now, for callers that
    /// already hold the cover bytes.
    #[cfg(test)]
    pub async fn get(
        &self,
        src: &Path,
        kind: Kind,
        variant: Variant,
        cover: Option<&[u8]>,
    ) -> Option<PathBuf> {
        let stamp = stamp_of(src).await?;
        let has_cover = cover.is_some();
        let bytes = cover.map(<[u8]>::to_vec);
        let loader: CoverLoader = Box::new(move || Box::pin(async move { bytes }));
        self.make(
            src,
            stamp,
            kind,
            variant,
            has_cover,
            loader,
            Priority::Viewing,
        )
        .await
    }

    /// Returns the cached thumbnail of `src` as it is at `stamp`, making it if
    /// need be.
    ///
    /// `has_cover` says whether a stored cover (PNG, JPEG or WebP, static or
    /// animated: the first frame is used) replaces the video's own image as
    /// the still, or as the first frame of the animation; `load_cover` fetches
    /// it only if the thumbnail has to be made. `None` if it cannot be made,
    /// if the cover comes back empty, or for [`Variant::Animated`] of a photo.
    ///
    /// The work runs detached from the caller: if every caller waiting for
    /// it goes away before it starts, it is dropped; once started, it
    /// finishes and is cached, so a request cancelled mid-way (a card
    /// scrolled out of view) does not throw the work away. A job waits for a
    /// slot at the highest `priority` of those waiting for it.
    pub async fn make(
        &self,
        src: &Path,
        stamp: Stamp,
        kind: Kind,
        variant: Variant,
        has_cover: bool,
        load_cover: CoverLoader,
        priority: Priority,
    ) -> Option<PathBuf> {
        if variant == Variant::Animated && kind != Kind::Video {
            return None;
        }
        let spec = Spec {
            src: src.to_owned(),
            stamp,
            kind,
            variant,
            embedded: self.shared.embedded,
            has_cover,
        };
        Arc::clone(&self.shared)
            .join(spec, load_cover, priority)
            .await
    }

    /// A WebP of `video` made from its own pictures alone, ignoring any stored
    /// or embedded cover, for writing into the file as its cover.
    ///
    /// [`Variant::Animated`] is the grid preview of a video with no preview
    /// stored in it: the very cache entry the grid uses. [`Variant::Still`] is the frame the
    /// still thumbnail uses (the middle of the video, else its start) at the
    /// same size, as a lossy WebP; it is made on each call, as it is wanted
    /// once.
    pub async fn generated(&self, video: &Path, variant: Variant) -> Option<Vec<u8>> {
        let path = match variant {
            Variant::Animated => {
                let spec = Spec {
                    src: video.to_owned(),
                    stamp: stamp_of(video).await?,
                    kind: Kind::Video,
                    variant,
                    embedded: false,
                    has_cover: false,
                };
                Arc::clone(&self.shared)
                    .join(spec, no_cover(), Priority::Viewing)
                    .await?
            }
            Variant::Still => {
                let shared = &self.shared;
                let waiting = shared.queue.enter();
                let _permit = shared.stills.acquire(Priority::Viewing).await;
                let mut working = waiting.start();
                let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                let tmp = shared.dir.join(format!("embed.{n}.tmp.webp"));
                let started = Instant::now();
                if video_thumb(video, &tmp, false, &WEBP_STILL_ARGS, shared.sizes.still).await
                    != Outcome::Done
                {
                    working.fail();
                    remove_temp_async(tmp).await;
                    return None;
                }
                let read = tmp.clone();
                let bytes = blocking(move || {
                    let bytes = std::fs::read(&read);
                    remove_temp(&read);
                    bytes
                })
                .await;
                return match bytes {
                    Some(Ok(b)) => {
                        tracing::info!(path = %video.display(), elapsed_ms = started.elapsed().as_millis(), "cover still generated");
                        Some(b)
                    }
                    Some(Err(e)) => {
                        tracing::warn!(path = %tmp.display(), error = %e, "cannot read generated still");
                        working.fail();
                        None
                    }
                    None => {
                        working.fail();
                        None
                    }
                };
            }
        };
        match blocking(move || std::fs::read(&path)).await? {
            Ok(b) => Some(b),
            Err(e) => {
                tracing::warn!(path = %video.display(), error = %e, "cannot read generated preview");
                None
            }
        }
    }
}

/// `src`'s stamp now, off the async workers.
async fn stamp_of(src: &Path) -> Option<Stamp> {
    let src = src.to_owned();
    blocking(move || match std::fs::metadata(&src) {
        Ok(m) => Stamp::of(&m),
        Err(e) => {
            tracing::warn!(path = %src.display(), error = %e, "cannot read thumbnail source metadata");
            None
        }
    })
    .await
    .flatten()
}

async fn remove_temp_async(tmp: PathBuf) {
    blocking(move || remove_temp(&tmp)).await;
}

impl Shared {
    /// Waits for the job making `spec`'s thumbnail, starting it if no one
    /// has yet.
    async fn join(
        self: Arc<Self>,
        spec: Spec,
        load_cover: CoverLoader,
        priority: Priority,
    ) -> Option<PathBuf> {
        let out = spec.out(&self.dir, self.sizes);
        let viewing = priority == Priority::Viewing;
        let mut rx = {
            let mut jobs = lock(&self.jobs);
            if let Some(job) = jobs.get(&out) {
                if viewing {
                    job.viewing
                        .send_if_modified(|v| !std::mem::replace(v, true));
                }
                job.result.subscribe()
            } else {
                let (result, rx) = watch::channel(None);
                let job = Arc::new(Job {
                    result,
                    viewing: watch::Sender::new(viewing),
                });
                jobs.insert(out.clone(), Arc::clone(&job));
                drop(jobs);
                tokio::spawn(Arc::clone(&self).drive(spec, out, load_cover, job));
                rx
            }
        };
        rx.wait_for(Option::is_some).await.ok()?.clone().flatten()
    }

    /// Runs one job to its end and tells everyone waiting.
    async fn drive(
        self: Arc<Self>,
        spec: Spec,
        out: PathBuf,
        load_cover: CoverLoader,
        job: Arc<Job>,
    ) {
        let mut load_cover = Some(load_cover);
        loop {
            if let Some(result) = self.run(&spec, &out, &mut load_cover, &job).await {
                // Published before the job is forgotten: whoever subscribes in
                // between sees the result straight away.
                job.result.send_replace(Some(result));
                lock(&self.jobs).remove(&out);
                return;
            }
            // Everyone left before it started. Someone may have joined since.
            let mut jobs = lock(&self.jobs);
            if job.result.receiver_count() == 0 {
                jobs.remove(&out);
                tracing::trace!(path = %spec.src.display(), variant = ?spec.variant, "thumbnail no longer wanted");
                return;
            }
        }
    }

    /// Makes the thumbnail unless it is cached. `None`: nobody was waiting
    /// any more by the time a slot came free, so it was not started.
    async fn run(
        &self,
        spec: &Spec,
        out: &Path,
        load_cover: &mut Option<CoverLoader>,
        job: &Job,
    ) -> Option<Option<PathBuf>> {
        let src = spec.src.as_path();
        let probe = out.to_owned();
        match blocking(move || Cached::of(&probe)).await {
            Some(Cached::Hit) => return Some(Some(out.to_owned())),
            Some(Cached::Failed) | None => return Some(None),
            Some(Cached::Miss) => {}
        }
        tracing::debug!(path = %src.display(), kind = ?spec.kind, variant = ?spec.variant, "thumbnail cache miss");
        let waiting = self.queue.enter();
        let slots = match spec.variant {
            Variant::Still => &self.stills,
            Variant::Animated => &self.previews,
        };
        let _permit = tokio::select! {
            permit = slot(slots, job.viewing.subscribe()) => permit,
            () = job.result.closed() => return None,
        };
        let mut working = waiting.start();
        // Another job may have finished (or failed) it while this one waited.
        let probe = out.to_owned();
        match blocking(move || Cached::of(&probe)).await {
            Some(Cached::Hit) => return Some(Some(out.to_owned())),
            Some(Cached::Failed) | None => return Some(None),
            Some(Cached::Miss) => {}
        }

        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let Some(name) = out.file_name() else {
            return Some(None);
        };
        let name = name
            .to_string_lossy()
            .replacen('.', &format!(".{n}.tmp."), 1);
        let tmp = self.dir.join(name);
        let started = Instant::now();

        let cover = if spec.has_cover {
            let loaded = match load_cover.take() {
                Some(load) => load().await,
                None => None,
            };
            let Some(bytes) = loaded else {
                tracing::debug!(path = %src.display(), "stored cover could not be read");
                working.fail();
                return Some(None);
            };
            Some(bytes)
        } else {
            None
        };
        let (kind, variant, embedded) = (spec.kind, spec.variant, spec.embedded);
        let px = self.sizes.still;
        let outcome = match (variant, kind, cover) {
            (Variant::Animated, _, cover) => {
                animated(src, &tmp, cover.as_deref(), self.sizes.preview()).await
            }
            (Variant::Still, _, Some(bytes)) => {
                let t = tmp.clone();
                image_job(src, "cover thumbnail", move || cover_thumb(&bytes, &t, px)).await
            }
            (Variant::Still, Kind::Photo, None) if is_avif(src) => avif_thumb(src, &tmp, px).await,
            (Variant::Still, Kind::Photo, None) => {
                let (s, t) = (src.to_owned(), tmp.clone());
                image_job(src, "photo thumbnail", move || photo_thumb(&s, &t, px)).await
            }
            (Variant::Still, Kind::Video, None) => {
                video_thumb(src, &tmp, embedded, &JPEG_ARGS, px).await
            }
        };

        let (dir, published, latest) = (
            self.dir.clone(),
            out.to_owned(),
            self.dir.join(latest_name(src, variant, embedded)),
        );
        let made = blocking(move || publish(&dir, outcome, &tmp, &published, &latest))
            .await
            .unwrap_or(false);
        let elapsed_ms = started.elapsed().as_millis();
        if made {
            tracing::debug!(path = %src.display(), ?kind, ?variant, elapsed_ms, "thumbnail generated");
            self.queue.made(started.elapsed());
            return Some(Some(out.to_owned()));
        }
        tracing::debug!(path = %src.display(), ?kind, ?variant, elapsed_ms, "thumbnail not made");
        working.fail();
        Some(None)
    }
}

/// A slot from `slots`, queued as viewed once `viewing` is (or becomes) true.
async fn slot(slots: &Slots, mut viewing: watch::Receiver<bool>) -> Permit<'_> {
    if !*viewing.borrow_and_update() {
        tokio::select! {
            permit = slots.acquire(Priority::Background) => return permit,
            // Gives up the place in the background queue.
            _ = viewing.wait_for(|v| *v) => {}
        }
    }
    slots.acquire(Priority::Viewing).await
}

/// Moves a finished thumbnail into place and records it as the file's latest,
/// or records the failure. True if there is now a thumbnail. Blocking.
fn publish(dir: &Path, outcome: Outcome, tmp: &Path, out: &Path, latest: &Path) -> bool {
    match outcome {
        Outcome::Done => match std::fs::rename(tmp, out) {
            Ok(()) => {
                remember(dir, out, latest);
                return true;
            }
            Err(e) => {
                tracing::error!(path = %out.display(), error = %e, "cannot publish thumbnail");
            }
        },
        // Remember it, so a broken file doesn't cost an ffmpeg run (up to
        // minutes, holding a slot) on every page load.
        Outcome::Failed => {
            if let Err(e) = std::fs::write(failure_marker(out), b"") {
                tracing::debug!(path = %out.display(), error = %e, "cannot record thumbnail failure");
            }
        }
        // Not the file's fault (no ffmpeg): try again next time.
        Outcome::Unavailable => {}
    }
    remove_temp(tmp);
    false
}

/// How long a failed thumbnail is not retried. Editing or replacing the
/// source changes its cache key, so it is retried at once regardless.
const FAILURE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// What the cache holds for one key.
enum Cached {
    Hit,
    /// Generating it failed less than [`FAILURE_TTL`] ago.
    Failed,
    Miss,
}

impl Cached {
    fn of(out: &Path) -> Cached {
        if out.is_file() {
            return Cached::Hit;
        }
        let recent = std::fs::metadata(failure_marker(out))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age < FAILURE_TTL);
        if recent { Cached::Failed } else { Cached::Miss }
    }
}

/// `<key>.jpg` -> `<key>.jpg.failed`: an empty file whose mtime is when
/// making `<key>.jpg` last failed.
fn failure_marker(out: &Path) -> PathBuf {
    let mut name = out.as_os_str().to_owned();
    name.push(".failed");
    PathBuf::from(name)
}

/// How making a thumbnail went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Done,
    /// The source can't be made into a thumbnail (undecodable, bad seek,
    /// timeout). Recorded, so it is not retried for a while.
    Failed,
    /// A tool is missing; nothing to remember about the file.
    Unavailable,
}

/// Runs blocking work (file I/O, image decoding) off the async workers.
/// `None` if the worker panicked.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| tracing::error!(error = %e, "thumbnail worker failed"))
        .ok()
}

/// Runs an `image`-crate job off the async workers and logs its failure.
async fn image_job(
    src: &Path,
    what: &str,
    f: impl FnOnce() -> image::ImageResult<()> + Send + 'static,
) -> Outcome {
    match blocking(f).await {
        Some(Ok(())) => Outcome::Done,
        Some(Err(e)) => {
            tracing::warn!(path = %src.display(), error = %e, "{what} failed");
            Outcome::Failed
        }
        None => Outcome::Failed,
    }
}

fn remove_temp(tmp: &Path) {
    if let Err(e) = std::fs::remove_file(tmp)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(path = %tmp.display(), error = %e, "cannot remove temporary file");
    }
}

/// Links `latest` to the thumbnail just published at `out` (copying it where
/// the cache's filesystem has no hard links), replacing the previous one.
fn remember(dir: &Path, out: &Path, latest: &Path) {
    if let Err(e) = link_into(dir, out, latest) {
        tracing::debug!(path = %latest.display(), error = %e, "cannot record the latest thumbnail");
    }
}

/// Atomically puts `from` at `to` as well, as a hard link (a copy where the
/// cache's filesystem has none), replacing whatever was there.
fn link_into(dir: &Path, from: &Path, to: &Path) -> std::io::Result<()> {
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("link.{n}.tmp"));
    let linked = std::fs::hard_link(from, &tmp)
        .or_else(|_| std::fs::copy(from, &tmp).map(drop))
        .and_then(|()| std::fs::rename(&tmp, to));
    if linked.is_err() {
        remove_temp(&tmp);
    }
    linked
}

/// The name of the latest thumbnail of `src`'s `variant` made with
/// `embedded`, whatever the file's stamp or cover then; see [`remember`].
fn latest_name(src: &Path, variant: Variant, embedded: bool) -> String {
    let (tag, ext) = match variant {
        Variant::Still => ("still", "jpg"),
        Variant::Animated => ("animated", "webp"),
    };
    let key = Key::new("thumb-latest")
        .os_str(src.as_os_str())
        .str(tag)
        .u64((embedded && variant == Variant::Still).into());
    format!("{}.{ext}", key.finish())
}

/// The cache file name for one thumbnail of `src` as it is at `stamp`
/// (mtime and size: replacing or editing the file changes the name).
/// Changing the strategy (or toggling embedded covers) must not keep serving
/// thumbnails made the old way, so those are part of it too. A stored cover
/// lives in the file, so editing it changes the stamp as well.
pub fn file_name(
    src: &Path,
    stamp: Stamp,
    kind: Kind,
    variant: Variant,
    cover: bool,
    embedded: bool,
    sizes: Sizes,
) -> String {
    let key = Key::new("thumb")
        .os_str(src.as_os_str())
        .i64(stamp.mtime_ns)
        .u64(stamp.size);
    // Only a size other than the default is keyed, so the default keeps the
    // names thumbnails had before sizes were configurable.
    let default = Sizes::default();
    let key = match variant {
        Variant::Still if sizes.still != default.still => {
            key.str("still-px").u64(sizes.still.into())
        }
        Variant::Animated if sizes.preview != default.preview => key
            .str("preview-px")
            .u64(sizes.preview.0.into())
            .u64(sizes.preview.1.into()),
        Variant::Still | Variant::Animated => key,
    };
    let (key, ext) = match (variant, cover) {
        (Variant::Still, true) => (key.str(COVER_KEY_TAG), "jpg"),
        (Variant::Still, false) if kind == Kind::Video => (
            key.str("video")
                .u64(VIDEO_CACHE_VERSION.into())
                .u64(embedded.into()),
            "jpg",
        ),
        (Variant::Still, false) => (key.str("photo"), "jpg"),
        // Embedded covers play no part in previews.
        (Variant::Animated, cover) => (key.str(ANIM_KEY_TAG).u64(cover.into()), "webp"),
    };
    format!("{}.{ext}", key.finish())
}

fn photo_thumb(src: &Path, dst: &Path, px: u32) -> image::ImageResult<()> {
    let mut decoder = image::ImageReader::open(src)?
        .with_guessed_format()?
        .into_decoder()?;
    let orientation = decoder.orientation()?; // honour EXIF rotation
    let mut img = image::DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    image::DynamicImage::ImageRgb8(img.thumbnail(px, px).into_rgb8())
        .save_with_format(dst, image::ImageFormat::Jpeg)
}

/// Thumbnail from encoded cover bytes (first frame of animated WebP).
/// AVIF photos go through ffmpeg rather than `image`: the `image` decoder
/// needs dav1d at build time and ignores tile grids (how cameras store large
/// AVIFs) and `irot`/`imir` rotation, which ffmpeg handles (rotation since
/// 8.0, tile grids since 8.1).
fn is_avif(src: &Path) -> bool {
    src.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("avif"))
}

/// Fits inside `px` x `px` without upscaling.
fn fit_filter(px: u32) -> String {
    format!("scale=w='min({px},iw)':h='min({px},ih)':force_original_aspect_ratio=decrease")
}

/// AVIF photo thumbnail: the first frame (animated AVIFs have several), fitted
/// like a cover. ffmpeg applies the image's rotation itself.
async fn avif_thumb(src: &Path, dst: &Path, px: u32) -> Outcome {
    let filter = fit_filter(px);
    match ffmpeg(
        src,
        dst,
        &[],
        &["-frames:v", "1", "-vf", &filter, "-q:v", "4"],
    )
    .await
    {
        Run::Done => Outcome::Done,
        Run::NoFfmpeg => Outcome::Unavailable,
        Run::Failed => {
            tracing::warn!(path = %src.display(), "AVIF thumbnail failed");
            Outcome::Failed
        }
    }
}

fn cover_thumb(bytes: &[u8], dst: &Path, px: u32) -> image::ImageResult<()> {
    let img = image::load_from_memory(bytes)?;
    // JPEG has no alpha channel; drop it.
    image::DynamicImage::ImageRgb8(img.thumbnail(px, px).into_rgb8())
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
    let run = Command::new(&*FFPROBE)
        .args(["-v", "error"])
        .args([
            "-show_entries",
            "format=duration:stream=index,codec_type:stream_disposition=attached_pic",
        ])
        .args(["-of", "flat=s=_", "-i"])
        .arg(src)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(FFPROBE_TIMEOUT, run).await {
        Ok(Ok(out)) if out.status.success() => parse_probe(&String::from_utf8_lossy(&out.stdout)),
        Ok(Ok(out)) => {
            let error = last_line(&out.stderr);
            tracing::debug!(path = %src.display(), status = %out.status, %error, "ffprobe failed; using fallback seeks");
            Probe::default()
        }
        Ok(Err(e)) => {
            tracing::warn!("could not run ffprobe ({e}); falling back to fixed seek offsets");
            Probe::default()
        }
        Err(_) => {
            tracing::warn!(path = %src.display(), "ffprobe timed out");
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
    let started = Instant::now();
    let run = Command::new(&*FFMPEG)
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .arg(dst)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(timeout, run).await {
        Ok(Ok(out)) => {
            let produced = tokio::fs::metadata(dst).await.is_ok_and(|m| m.len() > 0);
            let elapsed_ms = started.elapsed().as_millis();
            if out.status.success() && produced {
                tracing::trace!(path = %src.display(), elapsed_ms, "ffmpeg finished");
                Run::Done
            } else {
                let error = last_line(&out.stderr);
                tracing::debug!(path = %src.display(), status = %out.status, produced, elapsed_ms, %error, "ffmpeg did not produce a thumbnail");
                Run::Failed
            }
        }
        Ok(Err(e)) => {
            tracing::warn!(
                program = %Path::new(&*FFMPEG).display(),
                "could not run ffmpeg ({e}); video and AVIF thumbnails need ffmpeg on PATH or in FFMPEG"
            );
            Run::NoFfmpeg
        }
        Err(_) => {
            tracing::warn!(path = %src.display(), timeout_s = timeout.as_secs(), "ffmpeg timed out");
            Run::Failed
        }
    }
}

/// The last non-empty line a tool wrote to stderr: with `-v error`, the
/// reason it gave up.
pub(crate) fn last_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .chars()
        .take(300)
        .collect()
}

/// The ffmpeg and ffprobe binaries: `FFMPEG` / `FFPROBE` if set, else looked
/// up on `PATH`.
pub(crate) static FFMPEG: LazyLock<OsString> = LazyLock::new(|| tool("FFMPEG", "ffmpeg"));
pub(crate) static FFPROBE: LazyLock<OsString> = LazyLock::new(|| tool("FFPROBE", "ffprobe"));

fn tool(var: &str, default: &str) -> OsString {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.into())
}

/// Logs which ffmpeg and ffprobe will be used, once at startup.
pub fn log_tools() {
    tracing::info!(
        ffmpeg = %Path::new(&*FFMPEG).display(),
        ffprobe = %Path::new(&*FFPROBE).display(),
        "thumbnail tools"
    );
}

/// Video thumbnail: embedded cover if allowed and present, else a frame from
/// the middle of the video, else (unknown duration, or the seek produced no
/// frame) a frame from the start.
///
/// `encode` are the output's encoder options ([`JPEG_ARGS`] or
/// [`WEBP_STILL_ARGS`]); `px` is [`Sizes::still`].
async fn video_thumb(
    src: &Path,
    dst: &Path,
    use_embedded: bool,
    encode: &[&str],
    px: u32,
) -> Outcome {
    let probe = probe(src).await;

    if use_embedded && let Some(idx) = probe.cover_stream {
        // Covers are often portrait, so fit rather than scale to a width.
        let filter = fit_filter(px);
        let map = format!("0:{idx}");
        match ffmpeg(
            src,
            dst,
            &[],
            &[&["-map", &map, "-frames:v", "1", "-vf", &filter], encode].concat(),
        )
        .await
        {
            Run::Done => {
                tracing::debug!(path = %src.display(), "thumbnail strategy succeeded");
                return Outcome::Done;
            }
            Run::NoFfmpeg => return Outcome::Unavailable,
            Run::Failed => {
                tracing::warn!(
                    "embedded cover unusable in {}; generating a frame instead",
                    src.display()
                );
            }
        }
    }

    let scale = format!("scale={px}:-2");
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
            &[&["-frames:v", "1", "-vf", &scale], encode].concat(),
        )
        .await
        {
            Run::Done => {
                tracing::debug!(path = %src.display(), "thumbnail strategy succeeded");
                return Outcome::Done;
            }
            Run::NoFfmpeg => return Outcome::Unavailable,
            Run::Failed => {}
        }
    }
    tracing::warn!(path = %src.display(), "all video thumbnail strategies failed");
    Outcome::Failed
}

/// Which parts of a video an animated preview is made of.
#[derive(Debug, PartialEq)]
struct Plan {
    /// `(start, length)` in seconds of each clip, in order.
    clips: Vec<(f64, f64)>,
}

/// Evenly spaced clips over the video minus `trim` at each end. A video too
/// short to hold every clip becomes one clip covering the trimmed span, and an
/// unknown duration becomes one clip from the start.
fn plan_clips(duration: Option<f64>, p: Preview) -> Vec<(f64, f64)> {
    let total = f64::from(p.clips) * p.clip_secs;
    let Some(d) = duration else {
        return vec![(0.0, total)];
    };
    let start = d * p.trim;
    let span = d - 2.0 * start;
    if span < total {
        return vec![(start, span.max(p.clip_secs))];
    }
    let step = span / f64::from(p.clips);
    (0..p.clips)
        .map(|i| (start + f64::from(i) * step, p.clip_secs))
        .collect()
}

/// ffmpeg arguments (minus the output path) for `plan`. Each clip is its own
/// input, seeked with `-ss` before `-i` so only the clip is decoded; every
/// input is scaled to fill `p.width`x`p.height`, centre-cropped, resampled to
/// `p.fps` and concatenated into a looping lossy WebP.
fn preview_args(src: &Path, stream: Option<u32>, plan: &Plan, p: Preview) -> Vec<OsString> {
    let video = stream.map_or_else(|| "v:0".to_owned(), |i| i.to_string());
    let (w, h, fps) = (p.width, p.height, p.fps);
    let fill = format!(
        "scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h},setsar=1,format=yuv420p"
    );
    let clip_tail = format!("{fill},fps={fps},setpts=PTS-STARTPTS");

    // (input options, file, stream, filter) per concat segment.
    let mut inputs: Vec<(Vec<String>, &Path, String, &str)> = Vec::new();
    for &(start, len) in &plan.clips {
        let opts = vec![
            "-ss".into(),
            format!("{start:.3}"),
            "-t".into(),
            format!("{len:.3}"),
        ];
        inputs.push((opts, src, video.clone(), &clip_tail));
    }

    let mut args: Vec<OsString> = Vec::new();
    let mut graph = String::new();
    for (i, (opts, file, stream, tail)) in inputs.iter().enumerate() {
        args.extend(opts.iter().map(OsString::from));
        // A dozen inputs each pick a thread count of their own; for clips
        // this short, one decoding thread each keeps four jobs from
        // oversubscribing the cores and the memory of frame threading.
        args.extend(["-threads".into(), "1".into()]);
        args.extend(["-i".into(), file.as_os_str().to_owned()]);
        graph.push_str(&format!("[{i}:{stream}]{tail}[c{i}];"));
    }
    let n = inputs.len();
    let labels: String = (0..n).map(|i| format!("[c{i}]")).collect();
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

fn is_animated_webp(bytes: &[u8]) -> bool {
    sniff_mime(bytes) == Some("image/webp") && webp_is_animated(bytes)
}

/// Animated preview of `src` at `dst`; see the module docs. A `cover` that
/// is an animated WebP is the preview; any other is no business of it. If
/// the planned clips fail (e.g. a broken index), falls back to one clip from
/// the start. `p` is [`PREVIEW`] at the configured size.
async fn animated(src: &Path, dst: &Path, cover: Option<&[u8]>, p: Preview) -> Outcome {
    if let Some(bytes) = cover.filter(|b| is_animated_webp(b)) {
        // Already a preview (the editor embeds them): nothing to make.
        let (bytes, out) = (bytes.to_vec(), dst.to_owned());
        return match blocking(move || std::fs::write(&out, &bytes)).await {
            Some(Ok(())) => Outcome::Done,
            Some(Err(e)) => {
                tracing::warn!(path = %dst.display(), error = %e, "cannot write the embedded preview");
                Outcome::Unavailable
            }
            None => Outcome::Unavailable,
        };
    }
    let probe = probe(src).await;
    let plans = [
        Plan {
            clips: plan_clips(probe.duration, p),
        },
        Plan {
            clips: plan_clips(None, p),
        },
    ];
    let mut outcome = Outcome::Failed;
    for plan in &plans {
        let args = preview_args(src, probe.video_stream, plan, p);
        match run_ffmpeg(&args, src, dst, ANIM_TIMEOUT).await {
            Run::Done => {
                outcome = Outcome::Done;
                break;
            }
            Run::NoFfmpeg => {
                outcome = Outcome::Unavailable;
                break;
            }
            Run::Failed => tracing::debug!(path = %src.display(), ?plan, "preview plan failed"),
        }
    }
    if outcome == Outcome::Failed {
        tracing::warn!(path = %src.display(), "animated preview failed");
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{have_ffmpeg, scratch};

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
    fn clip_spacing() {
        let clips = plan_clips(Some(100.0), PREVIEW);
        assert_eq!(clips.len(), 12);
        assert!((clips[0].0 - 5.0).abs() < 1e-9);
        assert!((clips[1].0 - 12.5).abs() < 1e-9);
        let (last, len) = clips[11];
        assert!(
            last + len <= 95.0 + 1e-9,
            "last clip ends in the trimmed tail"
        );

        // Too short for 12 separate clips: one clip over the trimmed span.
        let clips = plan_clips(Some(5.0), PREVIEW);
        assert_eq!(clips.len(), 1);
        assert!((clips[0].0 - 0.25).abs() < 1e-9 && (clips[0].1 - 4.5).abs() < 1e-9);

        assert_eq!(plan_clips(None, PREVIEW), vec![(0.0, 9.0)]);
    }

    #[test]
    fn preview_args_shape() {
        let plan = Plan {
            clips: plan_clips(Some(100.0), PREVIEW),
        };
        let a: Vec<String> = preview_args(Path::new("a.mp4"), Some(1), &plan, PREVIEW)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        let graph = &a[a.iter().position(|a| a == "-filter_complex").unwrap() + 1];
        assert_eq!(a.iter().filter(|a| *a == "-i").count(), 12);
        assert_eq!(a.iter().filter(|a| *a == "-t").count(), 12);
        // Every input decodes on one thread.
        assert_eq!(a.iter().filter(|a| *a == "-threads").count(), 12);
        assert!(graph.starts_with("[0:1]scale=480:300:"), "{graph}");
        assert!(graph.contains("[11:1]scale=480:300:"), "{graph}");
        assert!(graph.ends_with("concat=n=12:v=1:a=0[out]"), "{graph}");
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

    fn rgb_at_centre(img: &image::RgbaImage) -> [u8; 3] {
        let [r, g, b, _] = img.get_pixel(img.width() / 2, img.height() / 2).0;
        [r, g, b]
    }

    const fn is_green([r, g, b]: [u8; 3]) -> bool {
        g > 200 && r < 60 && b < 60
    }

    const fn is_magenta([r, g, b]: [u8; 3]) -> bool {
        r > 200 && b > 200 && g < 60
    }

    #[tokio::test]
    async fn animated_preview_is_clips_only() {
        if !have_ffmpeg() {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let clip = make_clip(dir);
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();
        let out = thumbs
            .get(&clip, Kind::Video, Variant::Animated, None)
            .await
            .expect("preview");
        assert_eq!(out.extension().unwrap(), "webp");
        let frames = webp_frames(&out);
        // libwebp merges identical consecutive frames, so count time, not
        // frames: 12 clips of 0.75 s, each rounded up to whole source frames
        // (this clip is 10 fps).
        let total: f64 = frames.iter().map(|(_, ms)| ms).sum();
        assert!((8500.0..=11000.0).contains(&total), "{total} ms");
        let (first, _) = &frames[0];
        assert_eq!((first.width(), first.height()), (480, 300));
        assert!(
            rgb_at_centre(first)[0] > 200,
            "the first clip, from the red start"
        );
        // The clips cover all three colours.
        let reds = frames
            .iter()
            .filter(|(f, _)| rgb_at_centre(f)[0] > 200)
            .count();
        let blues = frames
            .iter()
            .filter(|(f, _)| rgb_at_centre(f)[2] > 200)
            .count();
        assert!(reds > 0 && blues > 0);

        // Photos have no animated variant.
        let photo = dir.join("p.png");
        image::RgbImage::new(8, 8).save(&photo).unwrap();
        assert!(
            thumbs
                .get(&photo, Kind::Photo, Variant::Animated, None)
                .await
                .is_none()
        );
    }

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_edge(" 640 "), Some(640));
        for bad in ["", "0", "15", "4097", "-480", "4.5", "big"] {
            assert_eq!(parse_edge(bad), None, "{bad}");
        }
        assert_eq!(parse_preview("640x400"), Some((640, 400)));
        assert_eq!(parse_preview(" 1280X720 "), Some((1280, 720)));
        // A bare width is 16:10, the height rounded to even.
        assert_eq!(parse_preview("480"), Some(Sizes::default().preview));
        assert_eq!(parse_preview("640"), Some((640, 400)));
        assert_eq!(parse_preview("500"), Some((500, 312)));
        for bad in [
            "641x400",
            "640x401",
            "640x",
            "x400",
            "640x400x2",
            "8x8",
            "16",
        ] {
            assert_eq!(parse_preview(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_a_non_default_size_changes_the_key() {
        let src = Path::new("/m/a.mp4");
        let stamp = Stamp {
            mtime_ns: 1,
            size: 2,
        };
        let name = |variant, sizes| file_name(src, stamp, Kind::Video, variant, false, true, sizes);
        let default = Sizes::default();
        let big_still = Sizes {
            still: 720,
            ..default
        };
        let big_preview = Sizes {
            preview: (640, 400),
            ..default
        };
        // The default is keyed as before sizes were configurable.
        assert_eq!(
            name(Variant::Still, default),
            format!(
                "{}.jpg",
                Key::new("thumb")
                    .os_str(src.as_os_str())
                    .i64(1)
                    .u64(2)
                    .str("video")
                    .u64(VIDEO_CACHE_VERSION.into())
                    .u64(1)
                    .finish()
            )
        );
        assert_ne!(
            name(Variant::Still, big_still),
            name(Variant::Still, default)
        );
        assert_ne!(
            name(Variant::Animated, big_preview),
            name(Variant::Animated, default)
        );
        // Each size keys only its own variant.
        assert_eq!(
            name(Variant::Animated, big_still),
            name(Variant::Animated, default)
        );
        assert_eq!(
            name(Variant::Still, big_preview),
            name(Variant::Still, default)
        );
    }

    #[tokio::test]
    async fn configured_sizes_are_used() {
        if !have_ffmpeg() {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let clip = make_clip(dir);
        let sizes = Sizes {
            still: 200,
            preview: (320, 180),
        };
        let thumbs = Thumbs::with_jobs(dir.join("cache"), true, 2, 1, sizes).unwrap();

        let still = thumbs
            .get(&clip, Kind::Video, Variant::Still, None)
            .await
            .expect("still");
        assert_eq!(image::open(&still).unwrap().width(), 200);
        let generated = thumbs.generated(&clip, Variant::Still).await.unwrap();
        let generated = image::load_from_memory(&generated).unwrap();
        assert_eq!(generated.width(), 200);

        let anim = thumbs
            .get(&clip, Kind::Video, Variant::Animated, None)
            .await
            .expect("preview");
        let (first, _) = &webp_frames(&anim)[0];
        assert_eq!((first.width(), first.height()), (320, 180));

        // Photos and covers fit within the box.
        let photo = dir.join("p.png");
        image::RgbImage::new(800, 400).save(&photo).unwrap();
        let thumb = thumbs
            .get(&photo, Kind::Photo, Variant::Still, None)
            .await
            .expect("photo");
        let img = image::open(&thumb).unwrap();
        assert_eq!((img.width(), img.height()), (200, 100));
    }

    #[tokio::test]
    async fn generated_covers_are_webp_from_the_video_itself() {
        if !have_ffmpeg() {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let clip = make_clip(dir);
        // An embedded (magenta) cover must not leak into what is generated,
        // even with embedded covers preferred for thumbnails.
        let covered = add_cover(dir, &clip, "mkv");
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();

        let still = thumbs.generated(&covered, Variant::Still).await.unwrap();
        assert_eq!(crate::meta::cover::sniff_mime(&still), Some("image/webp"));
        assert!(!crate::meta::cover::webp_is_animated(&still));
        let img = image::load_from_memory_with_format(&still, image::ImageFormat::WebP)
            .unwrap()
            .into_rgba8();
        assert_eq!(img.width(), THUMB_PX);
        assert!(is_green(rgb_at_centre(&img)), "middle frame, not the cover");

        let anim = thumbs.generated(&covered, Variant::Animated).await.unwrap();
        assert!(crate::meta::cover::webp_is_animated(&anim));
        let path = dir.join("anim.webp");
        std::fs::write(&path, &anim).unwrap();
        let frames = webp_frames(&path);
        assert!(frames.len() > 1);
        assert_eq!((frames[0].0.width(), frames[0].0.height()), (480, 300));
        assert!(!is_magenta(rgb_at_centre(&frames[0].0)), "no cover");
        // ... which the stored-cover pipeline accepts untouched.
        assert_eq!(
            crate::meta::cover::ingest(anim.clone()).unwrap().bytes,
            anim
        );

        let stray = std::fs::read_dir(dir.join("cache"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
        assert!(!stray);
    }

    #[tokio::test]
    async fn the_generated_preview_is_the_grids() {
        if !have_ffmpeg() {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let clip = make_clip(dir);
        // With an embedded cover too: previews never show covers.
        let covered = add_cover(dir, &clip, "mkv");
        let cache = dir.join("cache");
        let thumbs = Thumbs::new(cache.clone(), true).unwrap();
        let grid = thumbs
            .get(&covered, Kind::Video, Variant::Animated, None)
            .await
            .unwrap();
        let anim = thumbs.generated(&covered, Variant::Animated).await.unwrap();
        assert_eq!(anim, std::fs::read(&grid).unwrap());
        let previews = std::fs::read_dir(&cache)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".webp"))
            .count();
        assert_eq!(previews, 2, "the preview and its latest link, made once");
    }

    #[test]
    fn still_webp_quality_matches_covers() {
        let q = WEBP_STILL_ARGS[WEBP_STILL_ARGS
            .iter()
            .position(|a| *a == "-quality")
            .unwrap()
            + 1];
        assert_eq!(q.parse::<f32>().unwrap(), crate::meta::cover::WEBP_QUALITY);
    }

    #[tokio::test]
    async fn static_covers_stay_out_of_previews() {
        if !have_ffmpeg() {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let clip = make_clip(dir);
        let first = |out: PathBuf| rgb_at_centre(&webp_frames(&out)[0].0);

        let covered = add_cover(dir, &clip, "mp4");
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();
        let out = thumbs
            .get(&covered, Kind::Video, Variant::Animated, None)
            .await
            .unwrap();
        assert!(!is_magenta(first(out)), "no embedded cover");

        // A stored still is no preview: the clips are made all the same.
        let cover = image::RgbaImage::from_pixel(300, 900, image::Rgba([255, 0, 255, 255]));
        let mut webp = std::io::Cursor::new(Vec::new());
        cover.write_to(&mut webp, image::ImageFormat::WebP).unwrap();
        let stored = thumbs
            .get(&clip, Kind::Video, Variant::Animated, Some(webp.get_ref()))
            .await
            .unwrap();
        assert!(!is_magenta(first(stored)));
        let junk = thumbs
            .get(&clip, Kind::Video, Variant::Animated, Some(b"junk"))
            .await;
        assert!(junk.is_some());
        let stray = std::fs::read_dir(dir.join("cache"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
        assert!(!stray);
    }

    // ---- end-to-end, against real ffmpeg (skipped when it is not installed)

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
        let tmp = scratch();
        let dir = tmp.path();
        let clip = make_clip(dir);
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();
        let out = thumbs
            .get(&clip, Kind::Video, Variant::Still, None)
            .await
            .expect("thumbnail");
        let (_, [r, g, b]) = centre_rgb(&out);
        assert!(
            g > 200 && r < 60 && b < 60,
            "expected green middle frame, got {r},{g},{b}"
        );
    }

    /// Creates `dir/name`, last modified `age` ago.
    fn aged(dir: &Path, name: &str, age: Duration) {
        let p = dir.join(name);
        std::fs::write(&p, b"x").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    }

    #[test]
    fn prune_keeps_current_entries_and_drops_the_rest() {
        let tmp = scratch();
        let dir = tmp.path();
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();
        let cache = dir.join("cache");
        let stamp = Stamp {
            mtime_ns: 1_700_000_000_000_000_000,
            size: 1234,
        };
        let src = PathBuf::from("/media/pro/S/clip.mp4");
        let entry = FileEntry {
            name: "clip.mp4".into(),
            title: None,
            rel: "pro/S/clip.mp4".into(),
            kind: Kind::Video,
            size: stamp.size,
            stamp: Some(stamp),
        };
        let name = |variant, cover, embedded| {
            file_name(
                &src,
                stamp,
                Kind::Video,
                variant,
                cover,
                embedded,
                Sizes::default(),
            )
        };
        let old = Duration::from_secs(3 * 24 * 60 * 60);
        let fresh = Duration::from_secs(60);

        let keep = [
            name(Variant::Still, false, true),
            name(Variant::Still, true, true),
            name(Variant::Animated, false, true),
            name(Variant::Animated, true, true),
            // Recent failure of a current key.
            format!("{}.failed", name(Variant::Animated, true, true)),
            // Too young to judge: the index may not have caught up yet.
            "0123456789abcdef0123456789abcdef.jpg".to_owned(),
            "0123456789abcdef.7.tmp.jpg".to_owned(),
        ];
        for (i, n) in keep.iter().enumerate() {
            aged(&cache, n, if i < 4 { old } else { fresh });
        }
        let doomed = [
            // Made with embedded covers off, which no longer applies.
            name(Variant::Still, false, false),
            // A file that is gone, or an older version of this one.
            "ffffffffffffffffffffffffffffffff.webp".to_owned(),
            "ffffffffffffffffffffffffffffffff.webp.failed".to_owned(),
            // Old-style 64-bit key.
            "0123456789abcdef.jpg".to_owned(),
            // Abandoned temp file.
            "0123456789abcdef.3.tmp.cover.png".to_owned(),
        ];
        for n in &doomed {
            aged(&cache, n, old);
        }
        // An expired failure marker of a current key goes, its key stays.
        aged(
            &cache,
            &format!("{}.failed", name(Variant::Still, false, true)),
            FAILURE_TTL + fresh,
        );

        let swept = thumbs.prune(&[(src.clone(), entry)]);
        assert_eq!(swept.files, doomed.len() + 1);
        let mut left: Vec<String> = std::fs::read_dir(&cache)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut want = keep.to_vec();
        want.sort();
        assert_eq!(left, want);
    }

    fn stamp(path: &Path) -> Stamp {
        Stamp::of(&std::fs::metadata(path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn the_last_thumbnail_stands_in_until_the_new_one_is_made() {
        if !have_ffmpeg() {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let clip = make_clip(dir);
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();
        let get = async |variant| thumbs.get(&clip, Kind::Video, variant, None).await;
        let made = std::fs::read(get(Variant::Still).await.unwrap()).unwrap();
        assert!(
            thumbs
                .stale(&clip, Kind::Video, Variant::Still, false)
                .await
                .is_none(),
            "current"
        );
        assert!(
            thumbs
                .stale(&clip, Kind::Video, Variant::Animated, false)
                .await
                .is_none(),
            "never made"
        );

        // Replaced by something ffmpeg can't read: the old one stands in...
        std::fs::write(&clip, b"not a video").unwrap();
        let stale = thumbs
            .stale(&clip, Kind::Video, Variant::Still, false)
            .await
            .unwrap();
        assert_eq!(std::fs::read(stale).unwrap(), made);
        // ...until making the new one has been tried.
        assert!(get(Variant::Still).await.is_none());
        assert!(
            thumbs
                .stale(&clip, Kind::Video, Variant::Still, false)
                .await
                .is_none()
        );

        // A refresh is claimed once at a time.
        let thumbs = Arc::new(thumbs);
        let claim = thumbs.refresh(&clip, Variant::Still).unwrap();
        assert!(thumbs.refresh(&clip, Variant::Still).is_none());
        assert!(thumbs.refresh(&clip, Variant::Animated).is_some());
        drop(claim);
        assert!(thumbs.refresh(&clip, Variant::Still).is_some());
    }

    #[tokio::test]
    async fn requests_share_one_job_that_outlives_them() {
        if !have_ffmpeg() {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let clip = make_clip(dir);
        let thumbs = Arc::new(Thumbs::new(dir.join("cache"), true).unwrap());
        let request = || {
            let (thumbs, clip) = (Arc::clone(&thumbs), clip.clone());
            tokio::spawn(async move {
                thumbs
                    .get(&clip, Kind::Video, Variant::Animated, None)
                    .await
            })
        };
        let (a, b) = (request(), request());
        let jobs = || lock(&thumbs.shared.jobs).len();
        let deadline = Instant::now() + Duration::from_secs(10);
        while jobs() == 0 {
            assert!(Instant::now() < deadline, "no job started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(jobs(), 1, "both requests wait for one job");
        // Both requests go away (the cards scrolled out of view)...
        a.abort();
        b.abort();
        // ...and the preview is still made and cached.
        let out = thumbs
            .cache_path(&clip, Kind::Video, Variant::Animated, false)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        while !out.is_file() {
            assert!(Instant::now() < deadline, "preview never finished");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        while jobs() > 0 {
            assert!(Instant::now() < deadline, "job never forgotten");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn a_job_nobody_waits_for_any_more_is_not_started() {
        let tmp = scratch();
        let dir = tmp.path();
        let photo = dir.join("p.png");
        image::RgbImage::from_pixel(8, 8, image::Rgb([1, 2, 3]))
            .save(&photo)
            .unwrap();
        let thumbs =
            Arc::new(Thumbs::with_jobs(dir.join("cache"), true, 1, 1, Sizes::default()).unwrap());
        // Every still slot is taken, so the request queues...
        let busy = thumbs.shared.stills.acquire(Priority::Viewing).await;
        let waiting = {
            let (thumbs, photo) = (Arc::clone(&thumbs), photo.clone());
            tokio::spawn(async move { thumbs.get(&photo, Kind::Photo, Variant::Still, None).await })
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock(&thumbs.shared.jobs).is_empty() {
            assert!(Instant::now() < deadline, "no job started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // ...and leaves before a slot frees up: the job is dropped unmade.
        waiting.abort();
        while !lock(&thumbs.shared.jobs).is_empty() {
            assert!(Instant::now() < deadline, "job never dropped");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(busy);
        let out = thumbs
            .cache_path(&photo, Kind::Photo, Variant::Still, false)
            .unwrap();
        assert!(!out.exists());
        // Asked again, it is made.
        assert_eq!(
            thumbs.get(&photo, Kind::Photo, Variant::Still, None).await,
            Some(out)
        );
    }

    #[tokio::test]
    async fn viewed_thumbnails_queue_ahead_of_background_ones() {
        let tmp = scratch();
        let dir = tmp.path();
        let photos: Vec<_> = ["a", "b", "c"]
            .iter()
            .map(|n| {
                let p = dir.join(format!("{n}.png"));
                image::RgbImage::from_pixel(8, 8, image::Rgb([1, 2, 3]))
                    .save(&p)
                    .unwrap();
                p
            })
            .collect();
        let thumbs =
            Arc::new(Thumbs::with_jobs(dir.join("cache"), true, 1, 1, Sizes::default()).unwrap());
        let busy = thumbs.shared.stills.acquire(Priority::Viewing).await;
        let request = |photo: &PathBuf, priority| {
            let (thumbs, photo) = (Arc::clone(&thumbs), photo.clone());
            tokio::spawn(async move {
                let stamp = stamp_of(&photo).await.unwrap();
                let made = thumbs
                    .make(
                        &photo,
                        stamp,
                        Kind::Photo,
                        Variant::Still,
                        false,
                        no_cover(),
                        priority,
                    )
                    .await;
                assert!(made.is_some());
            })
        };
        let queued = async |want| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while thumbs.shared.stills.queued() != want {
                assert!(Instant::now() < deadline, "never queued as {want:?}");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let a = request(&photos[0], Priority::Background);
        queued((0, 1)).await;
        let b = request(&photos[1], Priority::Background);
        queued((0, 2)).await;
        let c = request(&photos[2], Priority::Viewing);
        queued((1, 2)).await;
        // Someone views `b`, which the backfill had queued: it moves up.
        let b_viewed = request(&photos[1], Priority::Viewing);
        queued((2, 1)).await;

        // The slots' own tests cover the order slots are handed out in.
        drop(busy);
        for job in [a, b, c, b_viewed] {
            job.await.unwrap();
        }
        assert_eq!(thumbs.shared.stills.queued(), (0, 0));
    }

    #[tokio::test]
    async fn edits_carry_thumbnails_over_unless_they_depend_on_the_cover() {
        if !have_ffmpeg() {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let clip = make_clip(dir);
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();
        let get = async |variant| thumbs.get(&clip, Kind::Video, variant, None).await;
        let still = std::fs::read(get(Variant::Still).await.unwrap()).unwrap();
        let anim = std::fs::read(get(Variant::Animated).await.unwrap()).unwrap();
        let unembedded = thumbs.generated(&clip, Variant::Animated).await.unwrap();

        // An "edit" that ffmpeg can't read back proves nothing is made again.
        let before = stamp(&clip);
        std::fs::write(&clip, b"edited").unwrap();
        let after = stamp(&clip);
        thumbs.carry_over(&clip, before, after, true);
        assert_eq!(
            std::fs::read(get(Variant::Still).await.unwrap()).unwrap(),
            still
        );
        assert_eq!(
            std::fs::read(get(Variant::Animated).await.unwrap()).unwrap(),
            anim
        );

        // A new cover: the still, which may show the embedded one, is not
        // carried over; the preview, made from the video alone, is.
        std::fs::write(&clip, b"edited again").unwrap();
        thumbs.carry_over(&clip, after, stamp(&clip), false);
        assert!(get(Variant::Still).await.is_none());
        assert_eq!(
            std::fs::read(get(Variant::Animated).await.unwrap()).unwrap(),
            anim
        );
        assert_eq!(
            thumbs.generated(&clip, Variant::Animated).await.unwrap(),
            unembedded
        );
    }

    #[tokio::test]
    async fn an_animated_cover_is_the_preview() {
        let tmp = scratch();
        let dir = tmp.path();
        let video = dir.join("v.mkv");
        std::fs::write(&video, b"never decoded").unwrap();
        // The smallest animated WebP header: RIFF, WEBP, VP8X with the
        // animation flag. Only sniffed, never decoded.
        let mut cover = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\x02".to_vec();
        cover.resize(30, 0);
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();
        let out = thumbs
            .get(&video, Kind::Video, Variant::Animated, Some(&cover))
            .await
            .unwrap();
        assert_eq!(std::fs::read(out).unwrap(), cover);
    }

    #[tokio::test]
    async fn failures_are_remembered_for_a_while() {
        if !have_ffmpeg() {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let broken = dir.join("broken.mp4");
        std::fs::write(&broken, b"not a video at all").unwrap();
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();
        assert!(
            thumbs
                .get(&broken, Kind::Video, Variant::Still, None)
                .await
                .is_none()
        );

        let out = thumbs
            .cache_path(&broken, Kind::Video, Variant::Still, false)
            .unwrap();
        let marker = failure_marker(&out);
        assert!(marker.is_file(), "failure recorded");
        assert!(matches!(Cached::of(&out), Cached::Failed));
        // A second request is answered from the marker: ffmpeg would rewrite it.
        let stamp = std::fs::metadata(&marker).unwrap().modified().unwrap();
        assert!(
            thumbs
                .get(&broken, Kind::Video, Variant::Still, None)
                .await
                .is_none()
        );
        assert_eq!(
            std::fs::metadata(&marker).unwrap().modified().unwrap(),
            stamp
        );

        // Once the marker is old enough, it is tried again.
        let old = std::time::SystemTime::now() - FAILURE_TTL - Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(&marker)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(matches!(Cached::of(&out), Cached::Miss));
    }

    #[tokio::test]
    async fn embedded_cover_overrides_generated_frame() {
        if !have_ffmpeg() {
            return;
        }
        let tmp = scratch();
        let dir = tmp.path();
        let clip = make_clip(dir);
        for ext in ["mp4", "mkv"] {
            let covered = add_cover(dir, &clip, ext);

            let on = Thumbs::new(dir.join(format!("cache-on-{ext}")), true).unwrap();
            let out = on
                .get(&covered, Kind::Video, Variant::Still, None)
                .await
                .expect("thumbnail");
            let (img, [r, g, b]) = centre_rgb(&out);
            assert!(
                r > 200 && b > 200 && g < 60,
                "{ext}: expected magenta cover, got {r},{g},{b}"
            );
            // 201x301 already fits in 480x480: not upscaled, aspect kept.
            assert_eq!((img.width(), img.height()), (201, 301), "{ext}");

            let off = Thumbs::new(dir.join(format!("cache-off-{ext}")), false).unwrap();
            let out = off
                .get(&covered, Kind::Video, Variant::Still, None)
                .await
                .expect("thumbnail");
            let (_, [r, g, b]) = centre_rgb(&out);
            assert!(
                g > 200 && r < 60 && b < 60,
                "{ext}: disabled -> expected green frame, got {r},{g},{b}"
            );
        }
    }

    #[tokio::test]
    async fn from_cover_makes_a_distinct_jpeg_thumbnail() {
        let tmp = scratch();
        let dir = tmp.path();
        let f = dir.join("a.mp4");
        std::fs::write(&f, b"not a real video").unwrap();
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();

        let big = image::RgbaImage::from_pixel(1200, 800, image::Rgba([255, 0, 255, 255]));
        let mut png = std::io::Cursor::new(Vec::new());
        big.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let mut webp = std::io::Cursor::new(Vec::new());
        big.write_to(&mut webp, image::ImageFormat::WebP).unwrap();

        let a = thumbs
            .get(&f, Kind::Video, Variant::Still, Some(png.get_ref()))
            .await
            .expect("png cover thumbnail");
        assert_ne!(
            Some(a.clone()),
            thumbs.cache_path(&f, Kind::Video, Variant::Still, false)
        );
        assert_eq!(
            image::guess_format(&std::fs::read(&a).unwrap()).unwrap(),
            image::ImageFormat::Jpeg
        );
        let (img, [r, g, b]) = centre_rgb(&a);
        assert_eq!((img.width(), img.height()), (480, 320));
        assert!(r > 200 && b > 200 && g < 60, "got {r},{g},{b}");

        // Same file stamp -> same cache entry; WebP covers decode too.
        assert_eq!(
            thumbs
                .get(&f, Kind::Video, Variant::Still, Some(webp.get_ref()))
                .await,
            Some(a.clone())
        );
        let _ = std::fs::remove_file(&a);
        let b = thumbs
            .get(&f, Kind::Video, Variant::Still, Some(webp.get_ref()))
            .await
            .expect("webp cover thumbnail");
        let (img, _) = centre_rgb(&b);
        assert!(img.width() <= 480 && img.height() <= 480);

        // Garbage covers fail cleanly and leave no temp files behind.
        std::fs::write(&f, b"changed, so a new key").unwrap();
        assert!(
            thumbs
                .get(&f, Kind::Video, Variant::Still, Some(b"junk"))
                .await
                .is_none()
        );
        let stray = std::fs::read_dir(dir.join("cache"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().contains(".tmp.jpg"));
        assert!(!stray);
    }

    #[tokio::test]
    async fn toggling_embedded_changes_cache_key() {
        let tmp = scratch();
        let dir = tmp.path();
        let f = dir.join("a.mp4");
        std::fs::write(&f, b"x").unwrap();
        let a = Thumbs::new(dir.join("c1"), true).unwrap().cache_path(
            &f,
            Kind::Video,
            Variant::Still,
            false,
        );
        let b = Thumbs::new(dir.join("c1"), false).unwrap().cache_path(
            &f,
            Kind::Video,
            Variant::Still,
            false,
        );
        assert_ne!(a, b);
        let pa = Thumbs::new(dir.join("c1"), true).unwrap().cache_path(
            &f,
            Kind::Photo,
            Variant::Still,
            false,
        );
        let pb = Thumbs::new(dir.join("c1"), false).unwrap().cache_path(
            &f,
            Kind::Photo,
            Variant::Still,
            false,
        );
        assert_eq!(pa, pb, "photo keys must not depend on the video setting");
    }

    /// The first AV1 encoder ffmpeg has, for writing AVIF test images.
    fn av1_encoder() -> Option<&'static str> {
        let out = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
            .ok()?;
        let list = String::from_utf8_lossy(&out.stdout).into_owned();
        ["libaom-av1", "libsvtav1", "librav1e"]
            .into_iter()
            .find(|e| {
                list.lines()
                    .any(|l| l.split_whitespace().nth(1) == Some(*e))
            })
    }

    #[tokio::test]
    async fn avif_photo_thumbnails_fit_without_upscaling() {
        let Some(enc) = av1_encoder().filter(|_| have_ffmpeg()) else {
            return;
        };
        let tmp = scratch();
        let dir = tmp.path();
        let avif = |name: &str, size: &str| {
            let out = dir.join(name);
            ff(&[
                "-f",
                "lavfi",
                "-i",
                &format!("color=c=0x00ff00:s={size}"),
                "-frames:v",
                "1",
                "-c:v",
                enc,
                out.to_str().unwrap(),
            ]);
            out
        };
        let wide = avif("wide.avif", "640x360");
        let small = avif("SMALL.AVIF", "200x400");
        let thumbs = Thumbs::new(dir.join("cache"), true).unwrap();

        for (src, want) in [(&wide, (480, 270)), (&small, (200, 400))] {
            let out = thumbs
                .get(src, Kind::Photo, Variant::Still, None)
                .await
                .unwrap_or_else(|| panic!("no thumbnail for {}", src.display()));
            let (img, [r, g, b]) = centre_rgb(&out);
            assert_eq!(img.dimensions(), want, "{}", src.display());
            assert!(
                g > 200 && r < 60 && b < 60,
                "expected green, got {r},{g},{b}"
            );
        }
    }
}
