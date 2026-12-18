//! From a library file to its thumbnail: which cache entry it maps to (with
//! or without its stored cover) and making it. Shared by the `/thumb` and
//! `/preview` routes and the full-library backfill.

use std::{path::PathBuf, sync::Arc};

use futures_util::{StreamExt, stream};

use crate::{
    blocking,
    clock::Clock,
    library::{Kind, Library},
    meta::{
        cache::MetaState,
        model::{CoverSlot, Stamp},
        store::MetaStore,
    },
    slots::Priority,
    tasks::thumbs::{BackfillRun, BackfillTask, Done},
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

/// What the backfill works with.
#[derive(Clone)]
struct Backfill {
    lib: Arc<Library>,
    meta: Arc<MetaStore>,
    thumbs: Arc<Thumbs>,
}

/// The "Generate all thumbnails" task: when triggered, makes every thumbnail
/// the site shows that isn't cached yet (stills of photos and videos, the
/// grid's animated previews of videos).
///
/// It keeps as many jobs going as [`Thumbs`] has slots, stills and previews
/// side by side, at [`Priority::Background`]: whatever is being viewed
/// meanwhile takes the next free slot, ahead of the backfill.
pub fn backfill(
    clock: Arc<dyn Clock>,
    lib: &Arc<Library>,
    meta: &Arc<MetaStore>,
    thumbs: &Arc<Thumbs>,
) -> Arc<BackfillTask> {
    let deps = Backfill {
        lib: Arc::clone(lib),
        meta: Arc::clone(meta),
        thumbs: Arc::clone(thumbs),
    };
    Arc::new_cyclic(|task: &std::sync::Weak<BackfillTask>| {
        let task = std::sync::Weak::clone(task);
        BackfillTask::new(clock, move || {
            let (Some(task), Ok(rt)) = (task.upgrade(), tokio::runtime::Handle::try_current())
            else {
                return false;
            };
            let deps = deps.clone();
            rt.spawn(async move {
                let run = task.begin();
                deps.run(&run).await;
                run.finish();
            });
            true
        })
    })
}

impl Backfill {
    async fn run(&self, run: &BackfillRun<'_>) {
        let lib = Arc::clone(&self.lib);
        let (stills, previews): (Vec<_>, Vec<_>) = blocking(move || {
            let covers = lib.folder_covers().into_iter();
            lib.files()
                .into_iter()
                .chain(covers)
                .flat_map(|(_, f)| {
                    let animated =
                        (f.kind == Kind::Video).then(|| (f.rel.clone(), Variant::Animated));
                    std::iter::once((f.rel, Variant::Still)).chain(animated)
                })
                .partition(|(_, variant)| *variant == Variant::Still)
        })
        .await;
        run.total((stills.len() + previews.len()) as u64);
        tracing::info!(
            stills = stills.len(),
            previews = previews.len(),
            "generating every thumbnail"
        );
        let (still_slots, preview_slots) = self.thumbs.slots();
        futures_util::future::join(
            self.drain(run, still_slots, stills),
            self.drain(run, preview_slots, previews),
        )
        .await;
        tracing::info!("every thumbnail generated");
    }

    /// Makes `jobs`, `slots` at a time.
    async fn drain(&self, run: &BackfillRun<'_>, slots: usize, jobs: Vec<(String, Variant)>) {
        let mut done = stream::iter(jobs)
            .map(|(rel, variant)| self.one(rel, variant))
            .buffer_unordered(slots);
        while let Some(d) = done.next().await {
            run.record(d);
        }
    }

    async fn one(&self, rel: String, variant: Variant) -> Done {
        let me = self.clone();
        let found = blocking(move || locate(&me.lib, &me.meta, &me.thumbs, &rel, variant)).await;
        let Some((source, cached)) = found else {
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
