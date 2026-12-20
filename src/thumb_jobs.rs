//! From a library file to its thumbnail: which cache entry it maps to (with
//! or without its stored cover) and making it. Shared by the `/thumb` and
//! `/preview` routes and the full-library backfill ([`BackfillPass`]).

use parking_lot::Mutex;
use std::{borrow::Cow, path::PathBuf, sync::Arc, time::Duration};

use futures_util::future::BoxFuture;

use crate::{
    clock::Clock,
    http::reply::blocking,
    library::{Kind, Library},
    meta::{
        cache::MetaState,
        model::{CoverSlot, Stamp},
        store::MetaStore,
    },
    pass::{Committed, Engine, File, Pass, Why},
    slots::Priority,
    tasks::{
        TaskId,
        thumbs::{BACKFILL, THUMBNAIL_FAILED},
    },
    thumbs::{self, Lookup, Thumbs, Variant},
};

/// Which thumbnail of which file is wanted.
pub struct Source {
    /// Relative path, the metadata store's key.
    pub key: String,
    pub path: PathBuf,
    pub stamp: Stamp,
    pub kind: Kind,
    pub variant: Variant,
    pub has_cover: bool,
}

/// Resolves `rel` and looks its `variant` up in the cache. `None` if it is
/// not a media file of the library, or (for a still) a folder with a
/// `cover.*` image. Blocking: a few `stat`s.
pub fn locate(
    lib: &Library,
    meta: &MetaStore,
    thumbs: &Thumbs,
    rel: &str,
    variant: Variant,
) -> Option<(Source, Lookup)> {
    let key = rel.trim_matches('/');
    let (path, kind, stamp) = match lib.media_entry(key) {
        Some(found) => found,
        // A folder card's picture is the still of its cover image.
        None if variant == Variant::Still => {
            let (path, stamp) = lib.folder_cover(key)?;
            (path, Kind::Photo, stamp)
        }
        None => return None,
    };
    // A picture stored in the file (set through the editor) beats a
    // generated one: the still for the still, the animated preview for the
    // preview. The metadata store says
    // whether there is one (until the pass has read the file, a frame is
    // used); its bytes are only read when a thumbnail has to be made.
    let has_cover = kind == Kind::Video
        && meta.cache().get(key).is_some_and(|r| match &r.state {
            MetaState::Ready(s) => match variant {
                Variant::Still => s.cover.is_some(),
                Variant::Animated => s.preview.is_some(),
            },
            _ => false,
        });
    // Without one, a video's still is the image beside it (`clip.jpg` for
    // `clip.mp4`), if there is one, made and cached like that photo's.
    let (path, kind, stamp) = match (kind, variant, has_cover) {
        (Kind::Video, Variant::Still, false) => lib
            .video_still(key)
            .map_or((path, kind, stamp), |(path, stamp)| {
                (path, Kind::Photo, stamp)
            }),
        _ => (path, kind, stamp),
    };
    let cached = thumbs.lookup(&path, stamp, kind, variant, has_cover);
    let source = Source {
        key: key.to_owned(),
        path,
        stamp,
        kind,
        variant,
        has_cover,
    };
    Some((source, cached))
}

/// The thumbnail of `src`, made if need be from its stored cover (if
/// `has_cover`), falling back to the video's own pictures. Someone viewing
/// it goes before background work in the queue for a slot.
pub async fn make(
    thumbs: &Thumbs,
    meta: &Arc<MetaStore>,
    src: Source,
    priority: Priority,
) -> Option<PathBuf> {
    let loader: thumbs::CoverLoader = {
        let (store, key, path) = (Arc::clone(meta), src.key.clone(), src.path.clone());
        let slot = match src.variant {
            Variant::Still => CoverSlot::Still,
            Variant::Animated => CoverSlot::Preview,
        };
        Box::new(move || {
            Box::pin(async move {
                match store.cover(&key, &path, slot).await {
                    Ok(Some((c, _))) => Some(c.bytes),
                    _ => None,
                }
            })
        })
    };
    let made = thumbs
        .make(
            &src.path,
            src.stamp,
            src.kind,
            src.variant,
            src.has_cover,
            loader,
            priority,
        )
        .await;
    if made.is_some() || !src.has_cover {
        return made;
    }
    // No stored cover after all, or an unreadable one: that shouldn't leave
    // the card empty.
    thumbs
        .make(
            &src.path,
            src.stamp,
            src.kind,
            src.variant,
            false,
            thumbs::no_cover(),
            priority,
        )
        .await
}

/// The "Generate all thumbnails" task, running.
pub type Backfill = Engine<BackfillPass>;

/// What one thumbnail of a backfill came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Done {
    Made,
    /// Already cached.
    Cached,
    /// Could not be made now, or failed recently and is not retried yet.
    Failed,
    /// The file went away since the run listed it.
    Gone,
}

/// Tallies of the current run, or of the last one once it has ended.
#[derive(Debug, Default, Clone, Copy)]
struct Tally {
    made: u64,
    cached: u64,
    failed: u64,
}

/// When triggered, makes every thumbnail the site shows that isn't cached
/// yet (stills of photos, videos and folder covers, the grid's animated
/// previews of videos).
///
/// It keeps as many jobs going as [`Thumbs`] has slots, stills and previews
/// side by side, at [`Priority::Background`]: whatever is being viewed
/// meanwhile takes the next free slot, ahead of the backfill.
pub struct BackfillPass {
    lib: Arc<Library>,
    meta: Arc<MetaStore>,
    thumbs: Arc<Thumbs>,
    tally: Mutex<Option<Tally>>,
}

/// Starts the backfill; it runs only when triggered.
pub fn backfill(
    clock: Arc<dyn Clock>,
    lib: &Arc<Library>,
    meta: &Arc<MetaStore>,
    thumbs: &Arc<Thumbs>,
) -> std::io::Result<Arc<Backfill>> {
    let pass = BackfillPass {
        lib: Arc::clone(lib),
        meta: Arc::clone(meta),
        thumbs: Arc::clone(thumbs),
        tally: Mutex::new(None),
    };
    let (stills, previews) = thumbs.slots();
    let task = Arc::new(Engine::start(
        Arc::new(pass),
        stills + previews,
        lib.root().to_owned(),
        clock,
    )?);
    let (me, lib) = (Arc::downgrade(&task), Arc::clone(lib));
    task.rescan_by(move || {
        let (Some(task), Ok(rt)) = (me.upgrade(), tokio::runtime::Handle::try_current()) else {
            return false;
        };
        let lib = Arc::clone(&lib);
        rt.spawn_blocking(move || {
            let files = lib
                .files()
                .into_iter()
                .chain(lib.folder_covers())
                .map(|(path, f)| File { rel: f.rel, path })
                .collect();
            task.all(files, Why::Rescan);
        });
        true
    });
    Ok(task)
}

impl BackfillPass {
    async fn one(self: Arc<Self>, rel: String, variant: Variant) -> Done {
        let me = Arc::clone(&self);
        let found = blocking(move || locate(&me.lib, &me.meta, &me.thumbs, &rel, variant)).await;
        // A panic (logged by the hook) is as good as gone.
        let Ok(Some((source, cached))) = found else {
            return Done::Gone;
        };
        let source = match cached {
            Lookup::Hit(_) => return Done::Cached,
            // Failed less than a day ago; retried once that has passed.
            Lookup::Failed if !source.has_cover => return Done::Failed,
            // As the routes do: a cover that can't be made into a thumbnail
            // leaves the file's own pictures.
            Lookup::Failed => Source {
                has_cover: false,
                ..source
            },
            Lookup::Miss { .. } => source,
        };
        match make(&self.thumbs, &self.meta, source, Priority::Background).await {
            Some(_) => Done::Made,
            None => Done::Failed,
        }
    }
}

impl Pass for BackfillPass {
    type Job = (String, Variant);
    type Key = (String, Variant);
    type Done = Done;

    const ID: TaskId = BACKFILL;
    const TRIGGERABLE: bool = true;
    const FAILED: (&'static str, &'static str, &'static str) = THUMBNAIL_FAILED;

    fn label(&self) -> Cow<'static, str> {
        "Generate all thumbnails".into()
    }

    fn detail(&self) -> Option<String> {
        let t = (*self.tally.lock())?;
        Some(format!(
            "{} made, {} already there, {} failed",
            t.made, t.cached, t.failed
        ))
    }

    fn key(job: &Self::Job) -> Self::Key {
        job.clone()
    }

    /// Only a rescan by hand: thumbnails are otherwise made when viewed.
    fn wanted(&self, file: File, why: Why) -> impl IntoIterator<Item = Self::Job> {
        let wanted = why == Why::Rescan;
        let animated = (wanted && Kind::from_path(&file.path) == Some(Kind::Video))
            .then(|| (file.rel.clone(), Variant::Animated));
        wanted
            .then_some((file.rel, Variant::Still))
            .into_iter()
            .chain(animated)
    }

    fn run(self: Arc<Self>, (rel, variant): Self::Job) -> BoxFuture<'static, Done> {
        Box::pin(self.one(rel, variant))
    }

    fn commit(&self, done: Done) -> Committed {
        let mut tally = self.tally.lock();
        let t = tally.get_or_insert_default();
        match done {
            Done::Made => t.made += 1,
            Done::Cached => t.cached += 1,
            Done::Failed => {
                t.failed += 1;
                return Committed::Failed;
            }
            Done::Gone => {}
        }
        Committed::Ok
    }

    /// Nothing to write: thumbnails are files of their own.
    fn flush(&self) -> Duration {
        Duration::from_secs(60 * 60)
    }

    fn rescanning(&self) {
        *self.tally.lock() = Some(Tally::default());
    }
}
