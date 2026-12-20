use std::{
    collections::HashMap,
    sync::atomic::{AtomicUsize, Ordering},
};

use futures_util::future::BoxFuture;
use mediasig::{ContainerStats, Signature};

use super::*;
use crate::{
    clock::ManualClock,
    pass::File,
    recommend::source::SignatureSource,
    similarity::store::FAILURE_MEMORY,
    tasks::{AlreadyRunning, BackgroundTask, Outcome, TaskStatus},
    testutil::scratch,
};

#[derive(Default)]
struct Fake {
    stamps: Mutex<HashMap<PathBuf, Stamp>>,
    /// Paths that fail to decode.
    broken: Mutex<HashSet<PathBuf>>,
    /// Paths whose stamp changes while they're decoded.
    changing: Mutex<HashSet<PathBuf>>,
    no_tools: std::sync::atomic::AtomicBool,
    calls: Mutex<Vec<PathBuf>>,
    active: AtomicUsize,
    peak: AtomicUsize,
}

fn stamp(n: i64) -> Stamp {
    Stamp {
        mtime_ns: n,
        size: 10,
    }
}

fn sig(path: &Path) -> Signature {
    let mut c = ContainerStats::new();
    c.geometry(path.as_os_str().len() as u32 * 10, 100, 25.0, 60.0);
    let mut s = Signature::EMPTY;
    s.set_container(&c);
    s
}

impl Extractor for Arc<Fake> {
    fn extract<'a>(
        &'a self,
        path: &'a Path,
        _kind: Kind,
    ) -> BoxFuture<'a, Result<Signature, ExtractError>> {
        Box::pin(async move {
            self.calls.lock().push(path.to_owned());
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            if self.no_tools.load(Ordering::SeqCst) {
                return Err(ExtractError::NoTools(std::io::ErrorKind::NotFound.into()));
            }
            if self.changing.lock().remove(path) {
                let mut stamps = self.stamps.lock();
                let s = stamps.get_mut(path).unwrap();
                s.mtime_ns += 1;
            }
            if self.broken.lock().contains(path) {
                return Err(ExtractError::Failed("broken".into()));
            }
            Ok(sig(path))
        })
    }
}

impl Fake {
    fn calls(&self) -> Vec<PathBuf> {
        let mut v = std::mem::take(&mut *self.calls.lock());
        v.sort();
        v
    }
}

struct World {
    tmp: tempfile::TempDir,
    fake: Arc<Fake>,
    ids: Arc<IdStore>,
    clock: Arc<ManualClock>,
    slots: Arc<Slots>,
}

impl World {
    fn new() -> Self {
        let tmp = scratch();
        let ids = Arc::new(IdStore::open(&tmp.path().join("cache")).unwrap());
        World {
            tmp,
            fake: Arc::default(),
            ids,
            clock: Arc::new(ManualClock::at_secs(1_000_000)),
            slots: Arc::new(Slots::new(4)),
        }
    }

    /// A library file `rel` with ID `n`, already hashed.
    fn file(&self, rel: &str, n: u8) {
        self.fake
            .stamps
            .lock()
            .insert(PathBuf::from(rel), stamp(i64::from(n)));
        self.ids.put(rel, stamp(i64::from(n)), MediaId([n; 16]));
    }

    fn store(&self) -> Arc<FeatureStore> {
        let ids = Arc::clone(&self.ids);
        Arc::new(
            FeatureStore::open(
                &self.tmp.path().join("cache"),
                Arc::new(move |id| ids.contains_id(id)),
                true,
                self.clock.now(),
            )
            .unwrap(),
        )
    }

    /// The library, as the catalogue hands it over: rel = path.
    fn files(ids: &IdStore) -> Vec<File> {
        let mut v: Vec<File> = ids
            .rels()
            .into_iter()
            .map(|r| File {
                path: PathBuf::from(&r),
                rel: r,
            })
            .collect();
        v.sort_by(|a, b| a.rel.cmp(&b.rel));
        v
    }

    /// Starts the pass, with the catalogue's first batch.
    /// A rescan by hand replays the library as the catalogue would.
    fn start(&self, store: Arc<FeatureStore>, jobs: usize) -> Arc<Features> {
        let fake = Arc::clone(&self.fake);
        let pass = FeaturePass::new(
            store,
            Arc::clone(&self.ids),
            Arc::new(Arc::clone(&self.fake)),
            Arc::clone(&self.slots),
            Arc::<ManualClock>::clone(&self.clock),
            Arc::new(move |p| fake.stamps.lock().get(p).copied()),
        );
        let clock = Arc::<ManualClock>::clone(&self.clock);
        let f = Arc::new(Features::start(Arc::new(pass), jobs, PathBuf::new(), clock).unwrap());
        let (me, ids) = (Arc::downgrade(&f), Arc::clone(&self.ids));
        f.rescan_by(move || {
            me.upgrade().is_some_and(|f| {
                f.all(Self::files(&ids), Why::Rescan);
                true
            })
        });
        f.all(Self::files(&self.ids), Why::Startup);
        f
    }

    fn hand_off(&self, f: &Features, rel: &str, n: u8) {
        self.file(rel, n);
        f.ready(rel, Path::new(rel), stamp(i64::from(n)), MediaId([n; 16]));
    }
}

fn paths(v: &[&str]) -> Vec<PathBuf> {
    v.iter().map(PathBuf::from).collect()
}

#[tokio::test]
async fn startup_walks_ids_without_signatures_and_publishes() {
    let w = World::new();
    w.file("a.mp4", 1);
    w.file("b.jpg", 2);
    w.file("notes.txt", 3);
    let f = w.start(w.store(), 1);
    f.wait_idle();
    assert_eq!(w.fake.calls(), paths(&["a.mp4", "b.jpg"]));
    let store = f.pass().store();
    assert_eq!(store.get(MediaId([1; 16])).map(|r| r.0), Some(Kind::Video));
    assert_eq!(store.get(MediaId([2; 16])).map(|r| r.0), Some(Kind::Photo));
    // Published on idle.
    assert_eq!(store.snapshot(Kind::Video).unwrap().index.len(), 1);
    assert!(matches!(
        f.status(),
        TaskStatus::Finished {
            outcome: Outcome::Ok,
            ..
        }
    ));
    assert_eq!(f.detail().as_deref(), Some("2 files done"));

    // A restart extracts nothing again.
    drop(f);
    let f = w.start(w.store(), 1);
    f.wait_idle();
    assert!(w.fake.calls().is_empty());
}

#[tokio::test]
async fn hand_offs_are_extracted_once() {
    let w = World::new();
    let f = w.start(w.store(), 2);
    f.wait_idle();
    w.hand_off(&f, "a.mp4", 1);
    w.hand_off(&f, "a.mp4", 1);
    // A duplicate file: same ID, nothing more to do.
    w.hand_off(&f, "copy.mp4", 1);
    f.wait_idle();
    assert_eq!(w.fake.calls(), paths(&["a.mp4"]));
    assert!(f.pass().store().has(MediaId([1; 16])));
    // Unknown kinds aren't handed on.
    w.hand_off(&f, "x.txt", 9);
    f.wait_idle();
    assert!(w.fake.calls().is_empty());
}

#[tokio::test]
async fn failures_wait_a_day_or_a_trigger() {
    let w = World::new();
    w.file("bad.mp4", 1);
    w.fake.broken.lock().insert("bad.mp4".into());
    let f = w.start(w.store(), 1);
    f.wait_idle();
    assert_eq!(w.fake.calls(), paths(&["bad.mp4"]));
    assert!(matches!(
        f.status(),
        TaskStatus::Finished { outcome: Outcome::Failed(ref why), .. } if why == "1 file could not be decoded"
    ));
    assert_eq!(
        f.detail().as_deref(),
        Some("0 files done; 1 failed in the last day")
    );

    // Not retried by a hand-off or a restart within the day.
    w.hand_off(&f, "bad.mp4", 1);
    f.wait_idle();
    drop(f);
    let f = w.start(w.store(), 1);
    f.wait_idle();
    assert!(w.fake.calls().is_empty());

    // A day later, a restart tries again.
    w.clock.advance(FAILURE_MEMORY);
    drop(f);
    let f = w.start(w.store(), 1);
    f.wait_idle();
    assert_eq!(w.fake.calls(), paths(&["bad.mp4"]));

    // A trigger tries again at once; this time it works.
    w.fake.broken.lock().clear();
    f.trigger().unwrap();
    f.wait_idle();
    assert_eq!(w.fake.calls(), paths(&["bad.mp4"]));
    assert!(f.pass().store().has(MediaId([1; 16])));
}

#[tokio::test]
async fn a_file_that_changes_while_read_is_discarded() {
    let w = World::new();
    w.file("a.mp4", 1);
    w.fake.changing.lock().insert("a.mp4".into());
    let f = w.start(w.store(), 1);
    f.wait_idle();
    assert_eq!(w.fake.calls(), paths(&["a.mp4"]));
    assert!(!f.pass().store().has(MediaId([1; 16])));
    assert_eq!(f.pass().store().failures(w.clock.now()), 0, "not a failure");
}

#[tokio::test]
async fn a_stale_id_is_skipped_without_decoding() {
    let w = World::new();
    w.file("a.mp4", 1);
    // Edited while the server was down: the ID store hasn't caught up.
    w.fake.stamps.lock().insert("a.mp4".into(), stamp(50));
    let f = w.start(w.store(), 1);
    f.wait_idle();
    assert!(w.fake.calls().is_empty());
}

#[tokio::test]
async fn missing_ffmpeg_stops_the_pass_until_triggered() {
    let w = World::new();
    w.file("a.mp4", 1);
    w.file("b.mp4", 2);
    w.fake.no_tools.store(true, Ordering::SeqCst);
    let f = w.start(w.store(), 1);
    f.wait_idle();
    assert_eq!(w.fake.calls().len(), 1, "gave up after the first");
    assert!(matches!(
        f.status(),
        TaskStatus::Finished { outcome: Outcome::Failed(ref why), .. } if why.starts_with("cannot run ffmpeg")
    ));
    assert_eq!(f.pass().store().failures(w.clock.now()), 0);

    w.fake.no_tools.store(false, Ordering::SeqCst);
    f.trigger().unwrap();
    f.wait_idle();
    assert_eq!(w.fake.calls(), paths(&["a.mp4", "b.mp4"]));
}

#[tokio::test]
async fn holds_at_most_jobs_slots() {
    let w = World::new();
    for (i, name) in ["a", "b", "c", "d", "e", "f"].iter().enumerate() {
        w.file(&format!("{name}.mp4"), i as u8 + 1);
    }
    let f = w.start(w.store(), 2);
    f.wait_idle();
    assert_eq!(w.fake.calls().len(), 6);
    assert_eq!(w.fake.peak.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn waits_behind_on_screen_thumbnails() {
    let w = World {
        slots: Arc::new(Slots::new(1)),
        ..World::new()
    };
    let held = w.slots.acquire(Priority::Viewing).await;
    w.file("a.mp4", 1);
    let f = w.start(w.store(), 1);
    // A thumbnail someone is looking at queues up behind the held slot too.
    let slots = Arc::clone(&w.slots);
    let fake = Arc::clone(&w.fake);
    let viewer = tokio::spawn(async move {
        let _p = slots.acquire(Priority::Viewing).await;
        // Got the slot before the queued background extraction.
        fake.calls.lock().len()
    });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(w.fake.calls().is_empty(), "no free slot yet");
    drop(held);
    assert_eq!(viewer.await.unwrap(), 0);
    f.wait_idle();
    assert_eq!(w.fake.calls(), paths(&["a.mp4"]));
}

#[tokio::test]
async fn trigger_while_running_is_refused() {
    let w = World::new();
    for (i, name) in ["a", "b", "c"].iter().enumerate() {
        w.file(&format!("{name}.mp4"), i as u8 + 1);
    }
    let f = w.start(w.store(), 1);
    // Wait until it is running.
    while !f.status().is_running() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(f.trigger(), Err(AlreadyRunning));
    f.wait_idle();
}
