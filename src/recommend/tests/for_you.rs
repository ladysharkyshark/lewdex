//! For you (#66).

use std::time::{Duration, SystemTime};

use super::*;
use crate::recommend::{
    Ranked, Viewer,
    foryou::{PAGE, TTL, cap_per_source, is_discovery_slot, seed},
};

const DAY: Duration = Duration::from_secs(86_400);

fn now() -> SystemTime {
    SystemTime::UNIX_EPOCH + DAY * 1000
}

fn days_ago(d: u32) -> SystemTime {
    now() - DAY * d
}

/// No discovery and no cap, so the pure ranking shows.
fn plain() -> Config {
    Config {
        tuning: Tuning {
            explore: 0.0,
            max_per_source: usize::MAX,
            ..Tuning::default()
        },
        ..Config::default()
    }
}

impl World {
    /// Gives every file its own content ID (its position + 1).
    fn with_ids(self) -> Self {
        for (i, f) in self.files.iter().enumerate() {
            self.set_id(f.rel, i as u128 + 1);
        }
        self
    }

    fn mid(&self, rel: &str) -> MediaId {
        MediaId::from_u128(self.id(rel).0 as u128 + 1)
    }

    fn ev(&self, rel: &str, signal: Signal, days: u32) -> Event {
        Event {
            id: self.mid(rel),
            signal,
            at: days_ago(days),
        }
    }

    fn ranked(
        &self,
        user: Option<(&str, u64, &[Event])>,
        kind: Kind,
        visible: Option<&[&str]>,
        at: SystemTime,
    ) -> Arc<Ranked> {
        let visible: Option<Vec<String>> =
            visible.map(|v| v.iter().map(|s| (*s).to_owned()).collect());
        let events: Vec<Event> = user.map(|u| u.2.to_vec()).unwrap_or_default();
        let read = move || events.clone();
        let viewer = user.map(|(user, revision, _)| Viewer {
            user,
            revision,
            signals: &read,
        });
        self.rec
            .for_you(viewer.as_ref(), kind, visible.as_deref(), at)
    }

    /// u1's videos, as if their signals had just changed (so never a
    /// cached list).
    fn videos(&self, events: &[Event]) -> Vec<String> {
        static REVISION: AtomicU64 = AtomicU64::new(1_000);
        let rev = REVISION.fetch_add(1, Ordering::Relaxed);
        names(&self.ranked(Some(("u1", rev, events)), Kind::Video, None, now()))
    }
}

fn names(r: &Ranked) -> Vec<String> {
    r.files.iter().map(|r| r.to_string()).collect()
}

/// Videos tagged by `n`'s index plus filler, so IDF has a library.
fn library() -> Vec<F> {
    let mut files = vec![
        f("pro/A/red1.mp4").tags(&["red"]).added(1),
        f("pro/A/red2.mp4").tags(&["red"]).added(2),
        f("pro/B/blue1.mp4").tags(&["blue"]).added(3),
        f("pro/B/blue2.mp4").tags(&["blue"]).added(4),
        f("pro/C/green.mp4").tags(&["green"]).added(5),
    ];
    files.extend(filler(4));
    files
}

// ------------------------------------------------------------- newest

#[test]
fn guests_see_the_newest_files_of_each_kind() {
    let w = World::new(vec![
        f("pro/A/old.mp4").added(1),
        f("pro/A/new.mp4").added(9),
        f("pro/A/mid.mkv").added(5),
        f("pro/A/p.jpg").added(7),
        f("amateur/J/q.png").added(3),
    ]);
    let v = w.ranked(None, Kind::Video, None, now());
    assert!(v.newest);
    assert_eq!(
        names(&v),
        ["pro/A/new.mp4", "pro/A/mid.mkv", "pro/A/old.mp4"]
    );
    let p = w.ranked(None, Kind::Photo, None, now());
    assert_eq!(names(&p), ["pro/A/p.jpg", "amateur/J/q.png"]);
}

#[test]
fn users_without_signals_of_a_kind_see_the_newest() {
    let w = World::with(plain(), library()).with_ids();
    let r = w.ranked(Some(("u1", 0, &[])), Kind::Video, None, now());
    assert!(r.newest);
    assert_eq!(names(&r)[0], "pro/C/green.mp4");
    // A photo like says nothing about videos.
    let mut files = library();
    files.push(f("pro/A/p.jpg").tags(&["red"]));
    let w = World::with(plain(), files).with_ids();
    let like_photo = [w.ev("pro/A/p.jpg", Signal::Like, 0)];
    let r = w.ranked(Some(("u1", 0, &like_photo)), Kind::Video, None, now());
    assert!(r.newest, "photos only shape the photo list");
}

#[test]
fn hidden_sections_never_show_up() {
    let w = World::new(vec![
        f("pro/A/a.mp4").added(1),
        f("amateur/J/b.mp4").added(2),
    ]);
    let r = w.ranked(None, Kind::Video, Some(&["pro"]), now());
    assert_eq!(names(&r), ["pro/A/a.mp4"]);
    let w = World::with(plain(), library()).with_ids();
    let likes = [w.ev("pro/A/red1.mp4", Signal::Like, 0)];
    let r = w.ranked(
        Some(("u1", 0, &likes)),
        Kind::Video,
        Some(&["amateur"]),
        now(),
    );
    assert!(r.files.is_empty(), "{:?}", names(&r));
}

// ------------------------------------------------------------- scoring

#[test]
fn files_like_the_ones_you_liked_come_first() {
    let w = World::with(plain(), library()).with_ids();
    let got = w.videos(&[w.ev("pro/A/red1.mp4", Signal::Like, 0)]);
    assert_eq!(got.len(), 9, "every video is listed once: {got:?}");
    assert_eq!(got[0], "pro/A/red2.mp4", "{got:?}");
    assert_eq!(
        got[1], "pro/A/red1.mp4",
        "the liked file itself stays, pushed below its twin: {got:?}"
    );
}

#[test]
fn disliked_files_are_dropped_and_push_their_kind_away() {
    let w = World::with(plain(), library()).with_ids();
    let got = w.videos(&[
        w.ev("pro/B/blue1.mp4", Signal::Dislike, 0),
        w.ev("pro/A/red1.mp4", Signal::Like, 0),
    ]);
    assert!(!got.contains(&"pro/B/blue1.mp4".to_owned()), "{got:?}");
    assert_eq!(got[0], "pro/A/red2.mp4");
    assert_eq!(
        got.last().unwrap(),
        "pro/B/blue2.mp4",
        "like a disliked file: below everything unrelated"
    );
}

#[test]
fn a_log_entry_counts_more_than_a_like() {
    let w = World::with(plain(), library()).with_ids();
    let got = w.videos(&[
        w.ev("pro/A/red1.mp4", Signal::Like, 30),
        w.ev("pro/B/blue1.mp4", Signal::Log, 30),
    ]);
    let pos = |r: &str| got.iter().position(|g| g == r).unwrap();
    assert!(pos("pro/B/blue2.mp4") < pos("pro/A/red2.mp4"), "{got:?}");
}

#[test]
fn old_signals_fade() {
    let w = World::with(plain(), library()).with_ids();
    // Three half-lives: 3 × 1/8 < 1.
    let got = w.videos(&[
        w.ev("pro/A/red1.mp4", Signal::Like, 0),
        w.ev("pro/B/blue1.mp4", Signal::Log, 360),
    ]);
    let pos = |r: &str| got.iter().position(|g| g == r).unwrap();
    assert!(pos("pro/A/red2.mp4") < pos("pro/B/blue2.mp4"), "{got:?}");
    // One half-life: 3 × 1/2 > 1.
    let got = w.videos(&[
        w.ev("pro/A/red1.mp4", Signal::Like, 0),
        w.ev("pro/B/blue1.mp4", Signal::Log, 120),
    ]);
    let pos = |r: &str| got.iter().position(|g| g == r).unwrap();
    assert!(pos("pro/B/blue2.mp4") < pos("pro/A/red2.mp4"), "{got:?}");
}

#[test]
fn liked_and_recently_logged_files_are_pushed_down() {
    let mut files = vec![
        f("pro/A/a1.mp4").tags(&["red", "wet"]),
        f("pro/A/a2.mp4").tags(&["red", "wet"]),
        f("pro/A/a3.mp4").tags(&["red", "dry"]),
    ];
    files.extend(filler(5));
    let w = World::with(plain(), files).with_ids();
    // a1 and a2 are each other's twins; a3 is a weaker match.
    let base = w.videos(&[w.ev("pro/A/a1.mp4", Signal::Log, 30)]);
    assert_eq!(&base[..3], ["pro/A/a1.mp4", "pro/A/a2.mp4", "pro/A/a3.mp4"]);

    let recent = w.videos(&[w.ev("pro/A/a1.mp4", Signal::Log, 3)]);
    assert_eq!(
        &recent[..3],
        ["pro/A/a2.mp4", "pro/A/a1.mp4", "pro/A/a3.mp4"],
        "logged 3 days ago: half its score"
    );

    let liked = w.videos(&[
        w.ev("pro/A/a1.mp4", Signal::Log, 30),
        w.ev("pro/A/a1.mp4", Signal::Like, 30),
    ]);
    assert_eq!(
        &liked[..3],
        ["pro/A/a2.mp4", "pro/A/a1.mp4", "pro/A/a3.mp4"],
        "liked: half its score"
    );

    let watched = w.videos(&[
        w.ev("pro/A/a1.mp4", Signal::Log, 30),
        w.ev("pro/A/a1.mp4", Signal::Watched, 30),
    ]);
    assert_eq!(
        &watched[..3],
        ["pro/A/a2.mp4", "pro/A/a1.mp4", "pro/A/a3.mp4"],
        "watched: half its score"
    );
}

#[test]
fn watching_alone_is_a_signal() {
    let w = World::with(plain(), library()).with_ids();
    let got = w.videos(&[w.ev("pro/A/red1.mp4", Signal::Watched, 0)]);
    let pos = |r: &str| got.iter().position(|g| g == r).unwrap();
    assert!(pos("pro/A/red2.mp4") < pos("pro/B/blue2.mp4"), "{got:?}");
}

#[test]
fn copies_of_a_signalled_file_count_once() {
    let w = World::with(plain(), library()).with_ids();
    // A second path with red1's content.
    w.set_id("pro/A/red2.mp4", w.id("pro/A/red1.mp4").0 as u128 + 1);
    let got = w.videos(&[w.ev("pro/A/red1.mp4", Signal::Dislike, 0)]);
    assert!(
        !got.iter().any(|r| r.starts_with("pro/A/red")),
        "a dislike follows the content to every copy: {got:?}"
    );
}

// ------------------------------------------------------------ discovery

#[test]
fn discovery_slots_are_spread_evenly() {
    let slots: Vec<usize> = (0..20).filter(|&i| is_discovery_slot(i, 0.2)).collect();
    assert_eq!(slots, [4, 9, 14, 19]);
    assert!((0..50).all(|i| !is_discovery_slot(i, 0.0)));
    assert!((0..50).all(|i| is_discovery_slot(i, 1.0)));
}

/// 41 videos: ten old ones like the one liked, 21 newer unrelated ones,
/// and the ten newest, which share a weaker tag with it. So the median
/// score is 0, and the newest quarter scores above it, all but `new20`.
fn discovery_library() -> Vec<F> {
    let mut files = Vec::new();
    for i in 0..10 {
        let rel: &'static str = Box::leak(format!("pro/A/old{i:02}.mp4").into_boxed_str());
        files.push(f(rel).tags(&["red", "outdoor"]).added(i));
    }
    for i in 0..31 {
        let rel: &'static str = Box::leak(format!("pro/B/new{i:02}.mp4").into_boxed_str());
        let tags: &[&'static str] = if i > 20 { &["outdoor"] } else { &["kitchen"] };
        files.push(f(rel).tags(tags).added(100 + i));
    }
    files
}

fn new_number(rel: &str) -> Option<u32> {
    rel.strip_prefix("pro/B/new")?
        .strip_suffix(".mp4")?
        .parse()
        .ok()
}

#[test]
fn every_fifth_slot_is_a_new_file_you_have_not_seen() {
    let w = World::with(
        Config {
            tuning: Tuning {
                max_per_source: usize::MAX,
                ..Tuning::default()
            },
            ..Config::default()
        },
        discovery_library(),
    )
    .with_ids();
    let events = [w.ev("pro/A/old00.mp4", Signal::Like, 0)];
    let got = w.videos(&events);
    assert_eq!(got.len(), 41);
    for i in [4, 9] {
        let n = new_number(&got[i]);
        assert!(n.is_some_and(|n| n > 20), "slot {i}: {got:?}");
    }
    for i in [0, 1, 2, 3, 5, 6, 7, 8] {
        assert!(got[i].starts_with("pro/A/old"), "slot {i}: {got:?}");
    }
    // The same user on the same day gets the same order.
    let later = now() + DAY / 2 - Duration::from_secs(1);
    let again = w.ranked(Some(("u1", 1, &events)), Kind::Video, None, later);
    assert_eq!(names(&again), got);
}

#[test]
fn discovery_order_depends_on_the_user_and_the_day() {
    assert_eq!(
        seed("u1", now()),
        seed("u1", now() + Duration::from_secs(60))
    );
    assert_ne!(seed("u1", now()), seed("u2", now()));
    assert_ne!(seed("u1", now()), seed("u1", now() + DAY));
}

#[test]
fn files_you_voted_on_or_logged_are_never_discovery() {
    let w = World::with(
        Config {
            tuning: Tuning {
                explore: 1.0,
                max_per_source: usize::MAX,
                ..Tuning::default()
            },
            ..Config::default()
        },
        discovery_library(),
    )
    .with_ids();
    let mut events = vec![w.ev("pro/A/old00.mp4", Signal::Like, 0)];
    for i in [21, 22, 23] {
        events.push(w.ev(&format!("pro/B/new{i}.mp4"), Signal::Like, 0));
    }
    events.push(w.ev("pro/B/new24.mp4", Signal::Log, 200));
    let got = w.videos(&events);
    // Every slot is a discovery slot, so the whole pool comes first.
    let mut pool: Vec<u32> = got[..6].iter().filter_map(|r| new_number(r)).collect();
    pool.sort_unstable();
    assert_eq!(pool, [25, 26, 27, 28, 29, 30], "{got:?}");
}

// ------------------------------------------------------- per-source cap

#[test]
fn at_most_three_cards_per_performer_or_studio_on_a_page() {
    let mut files = Vec::new();
    for i in 0..6 {
        let rel: &'static str = Box::leak(format!("pro/S/jane{i}.mp4").into_boxed_str());
        files.push(f(rel).tags(&["red"]).performers(&["Jane"]));
    }
    for i in 0..30 {
        let rel: &'static str = Box::leak(format!("pro/T{i:02}/x.mp4").into_boxed_str());
        files.push(f(rel).tags(&[if i < 10 { "red" } else { "blue" }]));
    }
    let w = World::with(
        Config {
            tuning: Tuning {
                explore: 0.0,
                ..Tuning::default()
            },
            ..Config::default()
        },
        files,
    )
    .with_ids();
    let got = w.videos(&[w.ev("pro/S/jane0.mp4", Signal::Like, 400)]);
    assert_eq!(got.len(), 36);
    let first = &got[..PAGE];
    let janes = first.iter().filter(|r| r.starts_with("pro/S/")).count();
    assert_eq!(janes, 3, "{first:?}");
    let second = &got[PAGE..];
    assert_eq!(
        second
            .iter()
            .take(3)
            .filter(|r| r.starts_with("pro/S/"))
            .count(),
        3,
        "the rest wait at the top of the next page: {second:?}"
    );
}

#[test]
fn the_cap_never_loses_a_file() {
    let a: Box<[Box<str>]> = Box::new(["studio:a".into()]);
    let none: Box<[Box<str>]> = Box::new([]);
    let files: Vec<FileId> = (0..10).map(FileId).collect();
    let sources = |f: FileId| -> &[Box<str>] { if f.0 < 7 { &a } else { &none } };
    let got = cap_per_source(&files, sources, 2, 4);
    let ids: Vec<u32> = got.iter().map(|f| f.0).collect();
    assert_eq!(ids, [0, 1, 7, 8, 2, 3, 9, 4, 5, 6]);
}

// ---------------------------------------------------------------- cache

#[test]
fn the_list_is_kept_until_something_it_depends_on_changes() {
    let mut w = World::with(plain(), library()).with_ids();
    let likes = [w.ev("pro/A/red1.mp4", Signal::Like, 0)];
    let token = |w: &World, rev: u64, at: SystemTime| {
        w.ranked(Some(("u1", rev, &likes)), Kind::Video, None, at)
            .token
    };
    let t1 = token(&w, 1, now());
    assert_eq!(token(&w, 1, now() + Duration::from_secs(60)), t1, "kept");
    let t2 = token(&w, 2, now());
    assert_ne!(t2, t1, "a vote or log entry rebuilds it");
    let t3 = token(&w, 2, now() + TTL);
    assert_ne!(t3, t2, "it expires");
    w.change(f("pro/A/red2.mp4").tags(&["blue"]));
    assert_ne!(
        token(&w, 2, now() + TTL),
        t3,
        "a library change rebuilds it"
    );
    // Each user and each set of sections has a list of its own.
    let other = w
        .ranked(Some(("u2", 2, &likes)), Kind::Video, None, now() + TTL)
        .token;
    assert_ne!(other, token(&w, 2, now() + TTL));
}

#[test]
fn signals_are_only_read_when_the_list_is_rebuilt() {
    use std::sync::atomic::AtomicUsize;
    let w = World::with(plain(), library()).with_ids();
    let reads = AtomicUsize::new(0);
    let likes = [w.ev("pro/A/red1.mp4", Signal::Like, 0)];
    let read = || {
        reads.fetch_add(1, Ordering::Relaxed);
        likes.to_vec()
    };
    let viewer = Viewer {
        user: "u1",
        revision: 7,
        signals: &read,
    };
    for _ in 0..3 {
        w.rec.for_you(Some(&viewer), Kind::Video, None, now());
    }
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

// --------------------------------------------------------------- config

#[test]
fn tuning_reads_every_setting() {
    let vars = [
        ("REC_W_LOG", "4"),
        ("REC_W_LIKE", "2"),
        ("REC_W_DISLIKE", "-3"),
        ("REC_W_WATCHED", "0.75"),
        ("REC_HALF_LIFE_DAYS", "30"),
        ("REC_RECENT_DAYS", "7"),
        ("REC_RECENT_FACTOR", "0.25"),
        ("REC_LIKED_FACTOR", "1"),
        ("REC_WATCHED_FACTOR", "0.75"),
        ("REC_EXPLORE", "0"),
        ("REC_MAX_PER_SOURCE", "5"),
    ];
    let c = Config::from_vars(&crate::settings::Vars::from_fn(|v| {
        vars.iter()
            .find(|(k, _)| *k == v)
            .map(|(_, x)| (*x).to_owned())
    }))
    .unwrap();
    assert_eq!(
        c.tuning,
        Tuning {
            log: 4.0,
            like: 2.0,
            dislike: -3.0,
            watched: 0.75,
            half_life_days: 30.0,
            recent_days: 7.0,
            recent_factor: 0.25,
            liked_factor: 1.0,
            watched_factor: 0.75,
            explore: 0.0,
            max_per_source: 5,
        }
    );
    for (var, bad) in [
        ("REC_W_LOG", "lots"),
        ("REC_W_LIKE", "inf"),
        ("REC_HALF_LIFE_DAYS", "0"),
        ("REC_RECENT_DAYS", "-1"),
        ("REC_RECENT_FACTOR", "1.5"),
        ("REC_LIKED_FACTOR", "-0.1"),
        ("REC_W_WATCHED", "nan"),
        ("REC_WATCHED_FACTOR", "2"),
        ("REC_EXPLORE", "2"),
        ("REC_MAX_PER_SOURCE", "0"),
        ("REC_MAX_PER_SOURCE", "1.5"),
    ] {
        let err = Config::from_vars(&crate::settings::Vars::from_fn(|v| {
            (v == var).then(|| bad.to_owned())
        }))
        .unwrap_err();
        assert_eq!(err.var, var, "{bad}");
    }
}
