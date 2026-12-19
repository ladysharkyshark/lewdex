use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use mediasig::{Family, SIGNATURE_LEN, Signature};
use proptest::prelude::*;

use super::{source::SignatureSet, *};
use crate::{
    index::{FileRecord, MetaState},
    library::Kind,
    mediaid::MediaId,
    meta::model::{Metadata, Snapshot, Stamp},
    text::SortKey,
};

mod for_you;

// ------------------------------------------------------------- fixtures

/// A file and what its metadata says.
#[derive(Clone, Default)]
struct F {
    rel: &'static str,
    title: Option<&'static str>,
    description: Option<&'static str>,
    tags: Vec<&'static str>,
    performers: Vec<&'static str>,
    /// Metadata still pending.
    pending: bool,
    /// When the app first saw it.
    added: i64,
}

fn f(rel: &'static str) -> F {
    F {
        rel,
        ..F::default()
    }
}

impl F {
    fn tags(mut self, t: &[&'static str]) -> Self {
        self.tags = t.to_vec();
        self
    }
    fn performers(mut self, p: &[&'static str]) -> Self {
        self.performers = p.to_vec();
        self
    }
    fn title(mut self, t: &'static str) -> Self {
        self.title = Some(t);
        self
    }
    fn description(mut self, d: &'static str) -> Self {
        self.description = Some(d);
        self
    }
    fn added(mut self, at: i64) -> Self {
        self.added = at;
        self
    }
    fn pending(mut self) -> Self {
        self.pending = true;
        self
    }

    fn record(&self) -> FileRecord {
        let name = self.rel.rsplit('/').next().unwrap();
        let meta = if self.pending {
            MetaState::Pending
        } else {
            MetaState::Ready(Arc::new(Snapshot {
                metadata: Metadata {
                    title: self.title.map(str::to_owned),
                    description: self.description.map(str::to_owned),
                    tags: self.tags.iter().map(|s| (*s).to_owned()).collect(),
                    performers: self.performers.iter().map(|s| (*s).to_owned()).collect(),
                    ..Metadata::default()
                },
                ..Snapshot::default()
            }))
        };
        FileRecord {
            rel: self.rel.into(),
            kind: Kind::from_path(std::path::Path::new(name)).unwrap(),
            size: 1,
            stamp: Some(stamp()),
            added: self.added,
            name_key: SortKey::new(name),
            title_key: FileRecord::title_key_of(&meta),
            still: None,
            meta,
        }
    }
}

fn stamp() -> Stamp {
    Stamp {
        mtime_ns: 1,
        size: 1,
    }
}

/// Content IDs by path. Paths not listed have no ID yet.
#[derive(Default)]
struct Ids {
    by_rel: Mutex<HashMap<String, MediaId>>,
    generation: Generation,
}

impl Ids {
    fn set(&self, rel: &str, id: u128) {
        self.by_rel
            .lock()
            .unwrap()
            .insert(rel.into(), MediaId::from_u128(id));
        self.generation.bump();
    }
}

impl ContentIds for Ids {
    fn id_of(&self, rel: &str, stamp: Option<Stamp>) -> Option<MediaId> {
        assert_eq!(
            stamp,
            Some(super::tests::stamp()),
            "the record's stamp is passed on"
        );
        self.by_rel.lock().unwrap().get(rel).copied()
    }
    fn rels_of(&self, id: MediaId) -> Vec<String> {
        let mut v: Vec<String> = self
            .by_rel
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, i)| **i == id)
            .map(|(r, _)| r.clone())
            .collect();
        v.sort();
        v
    }
    fn generation(&self) -> u64 {
        self.generation.get()
    }
}

/// Signatures set by hand, per kind.
#[derive(Default)]
struct Sigs {
    sets: Mutex<HashMap<Kind, Arc<SignatureSet>>>,
    generation: Generation,
}

impl Sigs {
    fn set(&self, kind: Kind, rows: &[(u128, Signature)]) {
        let set = SignatureSet {
            index: rows.iter().map(|(_, s)| *s).collect(),
            row_of: (0u32..)
                .zip(rows)
                .map(|(row, (id, _))| (MediaId::from_u128(*id), row))
                .collect(),
        };
        self.sets.lock().unwrap().insert(kind, Arc::new(set));
        self.generation.bump();
    }
}

impl SignatureSource for Sigs {
    fn snapshot(&self, kind: Kind) -> Option<Arc<SignatureSet>> {
        self.sets.lock().unwrap().get(&kind).cloned()
    }
    fn generation(&self) -> u64 {
        self.generation.get()
    }
}

/// A signature with only the visual family, its values following `look`.
fn visual(look: u8) -> Signature {
    let mut b = [0u8; SIGNATURE_LEN];
    for (i, v) in b.iter_mut().take(115).enumerate() {
        // Different looks point in clearly different directions.
        *v = ((i as u32 * (u32::from(look) * 37 + 11)) % 251) as u8;
    }
    b[SIGNATURE_LEN - 1] = Family::Visual.bit();
    Signature::from_bytes(b)
}

struct World {
    rec: Recommender,
    ids: Arc<Ids>,
    sigs: Arc<Sigs>,
    files: Vec<F>,
}

impl World {
    fn new(files: Vec<F>) -> Self {
        Self::with(Config::default(), files)
    }

    fn with(config: Config, files: Vec<F>) -> Self {
        let ids = Arc::new(Ids::default());
        let sigs = Arc::new(Sigs::default());
        let rec = Recommender::new(config, Arc::<Sigs>::clone(&sigs), Arc::<Ids>::clone(&ids));
        rec.apply(
            (0..)
                .zip(&files)
                .map(|(i, f)| (FileId(i), Some(f.record())))
                .collect(),
        );
        World {
            rec,
            ids,
            sigs,
            files,
        }
    }

    fn id(&self, rel: &str) -> FileId {
        FileId(self.files.iter().position(|f| f.rel == rel).unwrap() as u32)
    }

    fn change(&mut self, file: F) {
        let id = self.id(file.rel);
        self.rec.apply(vec![(id, Some(file.record()))]);
    }

    fn remove(&self, rel: &str) {
        self.rec.apply(vec![(self.id(rel), None)]);
    }

    /// More like this as an admin sees it.
    fn like(&self, rel: &str) -> Vec<String> {
        self.rec
            .more_like_this(rel, None)
            .iter()
            .map(|r| r.to_string())
            .collect()
    }

    fn like_in(&self, rel: &str, sections: &[&str]) -> Vec<String> {
        let v: Vec<String> = sections.iter().map(|s| (*s).to_owned()).collect();
        self.rec
            .more_like_this(rel, Some(&v))
            .iter()
            .map(|r| r.to_string())
            .collect()
    }
}

/// Unrelated filler, so that IDF has a library to work against.
fn filler(n: usize) -> Vec<F> {
    const NAMES: [&str; 8] = [
        "pro/X/f0.mp4",
        "pro/X/f1.mp4",
        "pro/X/f2.mp4",
        "pro/X/f3.mp4",
        "pro/X/f4.mp4",
        "pro/X/f5.mp4",
        "pro/X/f6.mp4",
        "pro/X/f7.mp4",
    ];
    const TAGS: [&str; 8] = ["t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7"];
    (0..n).map(|i| f(NAMES[i]).tags(&[TAGS[i]])).collect()
}

// ------------------------------------------------------------- metadata

#[test]
fn shared_features_rank_and_unrelated_files_are_left_out() {
    let mut files = vec![
        f("pro/A/q.mp4")
            .tags(&["anal", "outdoor"])
            .performers(&["Jane Doe"]),
        f("pro/B/both.mp4")
            .tags(&["anal", "outdoor"])
            .performers(&["Jane Doe"]),
        f("pro/B/one.mp4").tags(&["outdoor"]),
        f("pro/B/none.mp4").tags(&["kitchen"]),
    ];
    files.extend(filler(4));
    let w = World::new(files);
    assert_eq!(w.like("pro/A/q.mp4"), ["pro/B/both.mp4", "pro/B/one.mp4"]);
}

#[test]
fn videos_only_match_videos_and_photos_only_photos() {
    let mut files = vec![
        f("pro/A/q.mp4").tags(&["red"]),
        f("pro/A/v.mkv").tags(&["red"]),
        f("pro/A/p.jpg").tags(&["red"]),
        f("pro/A/p2.png").tags(&["red"]),
    ];
    files.extend(filler(4));
    let w = World::new(files);
    assert_eq!(w.like("pro/A/q.mp4"), ["pro/A/v.mkv"]);
    assert_eq!(w.like("pro/A/p.jpg"), ["pro/A/p2.png"]);
}

#[test]
fn the_file_itself_and_copies_of_it_are_excluded() {
    let mut files = vec![
        f("pro/A/q.mp4").tags(&["red"]),
        f("pro/A/copy.mp4").tags(&["red"]),
        f("pro/B/other.mp4").tags(&["red"]),
    ];
    files.extend(filler(4));
    let w = World::new(files);
    assert_eq!(w.like("pro/A/q.mp4"), ["pro/A/copy.mp4", "pro/B/other.mp4"]);
    w.ids.set("pro/A/q.mp4", 7);
    w.ids.set("pro/A/copy.mp4", 7);
    w.ids.set("pro/B/other.mp4", 8);
    assert_eq!(
        w.like("pro/A/q.mp4"),
        ["pro/B/other.mp4"],
        "the same content ID is no recommendation"
    );
}

#[test]
fn hidden_sections_never_show_up() {
    let mut files = vec![
        f("pro/A/q.mp4").tags(&["red"]).performers(&["Jane"]),
        f("amateur/Jane/best.mp4")
            .tags(&["red"])
            .performers(&["Jane"]),
        f("pro/B/ok.mp4").tags(&["red"]),
    ];
    files.extend(filler(4));
    let w = World::new(files);
    assert_eq!(
        w.like("pro/A/q.mp4"),
        ["amateur/Jane/best.mp4", "pro/B/ok.mp4"]
    );
    assert_eq!(w.like_in("pro/A/q.mp4", &["pro"]), ["pro/B/ok.mp4"]);
    assert!(w.like_in("pro/A/q.mp4", &[]).is_empty());
}

#[test]
fn rare_features_count_for_more_than_common_ones() {
    let mut files = vec![
        f("pro/A/q.mp4").tags(&["common", "rare"]),
        f("pro/A/rare.mp4").tags(&["rare"]),
        f("pro/A/c1.mp4").tags(&["common"]),
        f("pro/A/c2.mp4").tags(&["common"]),
        f("pro/A/c3.mp4").tags(&["common"]),
    ];
    files.extend(filler(5));
    let w = World::new(files);
    assert_eq!(w.like("pro/A/q.mp4")[0], "pro/A/rare.mp4");
}

#[test]
fn a_feature_every_file_has_links_nothing() {
    let files = (0..4)
        .map(|i| {
            f(["pro/A/a.mp4", "pro/A/b.mp4", "pro/A/c.mp4", "pro/A/d.mp4"][i]).tags(&["everywhere"])
        })
        .collect();
    let w = World::new(files);
    assert!(w.like("pro/A/a.mp4").is_empty());
}

#[test]
fn curated_fields_outweigh_title_words() {
    let mut files = vec![
        f("pro/A/q.mp4").title("Sunset beach").performers(&["Kim"]),
        f("pro/B/word.mp4").title("Morning beach"),
        f("pro/B/performer.mp4").performers(&["Kim"]),
    ];
    files.extend(filler(5));
    let w = World::new(files);
    assert_eq!(
        w.like("pro/A/q.mp4"),
        ["pro/B/performer.mp4", "pro/B/word.mp4"]
    );
}

#[test]
fn words_in_one_file_or_most_files_are_dropped() {
    // "unique" is only in q; "the" is in 4 of 6 files (over half).
    let files = vec![
        f("pro/A/q.mp4").title("the unique shower"),
        f("pro/A/a.mp4").title("the garden"),
        f("pro/A/b.mp4").title("the kitchen"),
        f("pro/A/c.mp4").title("the shower"),
        f("pro/A/d.mp4").title("pool"),
        f("pro/A/e.mp4").title("bed"),
    ];
    let w = World::new(files);
    assert_eq!(
        w.like("pro/A/q.mp4"),
        ["pro/A/c.mp4"],
        "only the shared rare word links files"
    );
}

#[test]
fn description_words_count_too() {
    let mut files = vec![
        f("pro/A/q.mp4").description("A long scene in a sauna."),
        f("pro/B/s.mp4").description("Sauna time"),
    ];
    files.extend(filler(4));
    let w = World::new(files);
    assert_eq!(w.like("pro/A/q.mp4"), ["pro/B/s.mp4"]);
}

#[test]
fn case_and_accents_do_not_split_features() {
    let mut files = vec![
        f("pro/A/q.mp4").performers(&["Zoë Doe"]),
        f("pro/B/s.mp4").performers(&["ZOE DOE"]),
    ];
    files.extend(filler(4));
    let w = World::new(files);
    assert_eq!(w.like("pro/A/q.mp4"), ["pro/B/s.mp4"]);
}

#[test]
fn a_tag_and_a_performer_with_the_same_name_stay_apart() {
    let mut files = vec![
        f("pro/A/q.mp4").tags(&["kim"]),
        f("pro/B/s.mp4").performers(&["Kim"]),
    ];
    files.extend(filler(4));
    let w = World::new(files);
    assert!(w.like("pro/A/q.mp4").is_empty());
}

#[test]
fn every_level_of_the_studio_chain_is_a_feature() {
    let mut files = vec![
        f("pro/Big/Sub/q.mp4"),
        f("pro/Big/Sub/same-sub.mp4"),
        f("pro/Big/Other/same-top.mp4"),
        f("pro/Elsewhere/no.mp4"),
    ];
    files.extend(filler(6));
    let w = World::new(files);
    assert_eq!(
        w.like("pro/Big/Sub/q.mp4"),
        ["pro/Big/Sub/same-sub.mp4", "pro/Big/Other/same-top.mp4"]
    );
}

#[test]
fn the_folder_performer_and_collections_count() {
    let mut files = vec![
        f("amateur/Jane/Trip/q.mp4"),
        f("amateur/Jane/Trip/same.mp4"),
        f("amateur/Jane/Home/person.mp4"),
        f("amateur/Kim/Trip/name-only.mp4"),
    ];
    files.extend(filler(6));
    let w = World::new(files);
    let got = w.like("amateur/Jane/Trip/q.mp4");
    assert_eq!(got[0], "amateur/Jane/Trip/same.mp4");
    assert!(got.contains(&"amateur/Jane/Home/person.mp4".to_owned()));
}

#[test]
fn edits_and_removals_are_followed() {
    let mut files = vec![
        f("pro/A/q.mp4").tags(&["red"]),
        f("pro/B/a.mp4").tags(&["red"]),
        f("pro/C/b.mp4").tags(&["blue"]),
    ];
    files.extend(filler(4));
    let mut w = World::new(files);
    assert_eq!(w.like("pro/A/q.mp4"), ["pro/B/a.mp4"]);
    w.change(f("pro/C/b.mp4").tags(&["red"]));
    assert_eq!(
        w.like("pro/A/q.mp4"),
        ["pro/B/a.mp4", "pro/C/b.mp4"],
        "the cache was dropped"
    );
    w.remove("pro/B/a.mp4");
    assert_eq!(w.like("pro/A/q.mp4"), ["pro/C/b.mp4"]);
    assert!(
        w.like("pro/B/a.mp4").is_empty(),
        "a removed file has no recommendations"
    );
}

#[test]
fn pending_metadata_still_gets_path_features() {
    let mut files = vec![
        f("pro/Big/q.mp4").pending(),
        f("pro/Big/a.mp4").tags(&["red"]),
        f("pro/Big/b.mp4").pending(),
    ];
    files.extend(filler(6));
    let w = World::new(files);
    // Both share the studio; b has nothing else, so it is the closer one.
    assert_eq!(w.like("pro/Big/q.mp4"), ["pro/Big/b.mp4", "pro/Big/a.mp4"]);
}

#[test]
fn at_most_24_cards() {
    let names: Vec<&'static str> = (0..40)
        .map(|i| &*Box::leak(format!("pro/A/{i:02}.mp4").into_boxed_str()))
        .collect();
    let mut files: Vec<F> = names.iter().map(|n| f(n).tags(&["shared"])).collect();
    files.extend(filler(8));
    files.extend(
        (0..40).map(|i| f(Box::leak(format!("pro/Z/{i}.jpg").into_boxed_str())).tags(&["other"])),
    );
    let w = World::new(files);
    assert_eq!(w.like("pro/A/00.mp4").len(), MORE_LIKE_THIS);
}

#[test]
fn unknown_files_get_nothing() {
    let w = World::new(filler(3));
    assert!(w.like("pro/nope.mp4").is_empty());
}

// ----------------------------------------------------------- blending

#[test]
fn visual_similarity_breaks_metadata_ties() {
    let mut files = vec![
        f("pro/A/q.mp4").tags(&["red"]),
        f("pro/A/looks-alike.mp4").tags(&["red"]),
        f("pro/A/looks-different.mp4").tags(&["red"]),
        f("pro/Z/z.mp4").tags(&["blue"]),
    ];
    files.extend(filler(4));
    let w = World::new(files);
    // Without signatures the tie goes by path.
    assert_eq!(
        w.like("pro/A/q.mp4"),
        ["pro/A/looks-alike.mp4", "pro/A/looks-different.mp4"]
    );
    for (rel, id) in [
        ("pro/A/q.mp4", 1),
        ("pro/A/looks-alike.mp4", 2),
        ("pro/A/looks-different.mp4", 3),
        ("pro/Z/z.mp4", 4),
    ] {
        w.ids.set(rel, id);
    }
    // Swap the names' looks so the path order would be wrong.
    w.sigs.set(
        Kind::Video,
        &[
            (1, visual(1)),
            (2, visual(2)),
            (3, visual(1)),
            (4, visual(3)),
        ],
    );
    assert_eq!(
        w.like("pro/A/q.mp4"),
        ["pro/A/looks-different.mp4", "pro/A/looks-alike.mp4"],
        "the visually closer file wins the metadata tie"
    );
}

#[test]
fn a_file_with_no_metadata_match_can_still_rank_by_its_look() {
    let mut files = vec![
        f("pro/A/q.mp4").tags(&["red"]),
        f("pro/B/twin.mp4"),
        f("pro/C/other.mp4"),
        f("pro/D/third.mp4"),
    ];
    files.extend(filler(4));
    let w = World::new(files);
    assert!(w.like("pro/A/q.mp4").is_empty());
    for (rel, id) in [
        ("pro/A/q.mp4", 1),
        ("pro/B/twin.mp4", 2),
        ("pro/C/other.mp4", 3),
        ("pro/D/third.mp4", 4),
    ] {
        w.ids.set(rel, id);
    }
    w.sigs.set(
        Kind::Video,
        &[
            (1, visual(1)),
            (2, visual(1)),
            (3, visual(2)),
            (4, visual(3)),
        ],
    );
    let got = w.like("pro/A/q.mp4");
    assert_eq!(got.first().map(String::as_str), Some("pro/B/twin.mp4"));
}

#[test]
fn signatures_of_the_other_kind_are_not_used() {
    let mut files = vec![
        f("pro/A/q.mp4").tags(&["red"]),
        f("pro/A/a.mp4").tags(&["red"]),
    ];
    files.extend(filler(4));
    let w = World::new(files);
    w.ids.set("pro/A/q.mp4", 1);
    w.ids.set("pro/A/a.mp4", 2);
    w.sigs.set(Kind::Photo, &[(1, visual(1)), (2, visual(1))]);
    assert_eq!(w.like("pro/A/q.mp4"), ["pro/A/a.mp4"]);
}

#[test]
fn metadata_only_weights_ignore_signatures() {
    let config = Config {
        families: Weights::from_families(1.0, 0.0, 0.0),
        ..Config::default()
    };
    let mut files = vec![f("pro/A/q.mp4").tags(&["red"]), f("pro/B/twin.mp4")];
    files.extend(filler(4));
    let w = World::with(config, files);
    w.ids.set("pro/A/q.mp4", 1);
    w.ids.set("pro/B/twin.mp4", 2);
    w.sigs.set(
        Kind::Video,
        &[(1, visual(1)), (2, visual(1)), (3, visual(4))],
    );
    assert!(w.like("pro/A/q.mp4").is_empty());
}

#[test]
fn new_signatures_drop_the_cache() {
    let mut files = vec![f("pro/A/q.mp4"), f("pro/B/twin.mp4"), f("pro/C/c.mp4")];
    files.extend(filler(4));
    let w = World::new(files);
    w.ids.set("pro/A/q.mp4", 1);
    w.ids.set("pro/B/twin.mp4", 2);
    w.ids.set("pro/C/c.mp4", 3);
    assert!(w.like("pro/A/q.mp4").is_empty());
    w.sigs.set(
        Kind::Video,
        &[(1, visual(1)), (2, visual(1)), (3, visual(5))],
    );
    assert_eq!(
        w.like("pro/A/q.mp4").first().map(String::as_str),
        Some("pro/B/twin.mp4")
    );
}

#[test]
fn a_changed_content_id_drops_the_cache_even_at_the_same_count() {
    // The real ID store, not the fake: its generation is what's under test.
    let dir = crate::testutil::scratch();
    let ids = Arc::new(crate::mediaid::store::IdStore::open(dir.path()).unwrap());
    let sigs = Arc::new(Sigs::default());
    let rec = Recommender::new(
        Config::default(),
        Arc::<Sigs>::clone(&sigs),
        Arc::<crate::mediaid::store::IdStore>::clone(&ids),
    );
    let mut files = vec![f("pro/A/q.mp4"), f("pro/B/twin.mp4"), f("pro/C/c.mp4")];
    files.extend(filler(4));
    rec.apply(
        (0..)
            .zip(&files)
            .map(|(i, f)| (FileId(i), Some(f.record())))
            .collect(),
    );
    let set = |rel: &str, id: u128| ids.put(rel, stamp(), MediaId::from_u128(id));
    set("pro/A/q.mp4", 1);
    set("pro/B/twin.mp4", 2);
    set("pro/C/c.mp4", 3);
    sigs.set(
        Kind::Video,
        &[(1, visual(1)), (2, visual(1)), (3, visual(5))],
    );
    let first = |rec: &Recommender| rec.more_like_this("pro/A/q.mp4", None).first().cloned();
    assert_eq!(first(&rec).as_deref(), Some("pro/B/twin.mp4"));

    // Swap two IDs: the count stays at three.
    let (count, before) = (ids.len(), rec.versions());
    set("pro/B/twin.mp4", 3);
    set("pro/C/c.mp4", 2);
    assert_eq!(ids.len(), count);
    assert_ne!(rec.versions(), before, "For you compares the same versions");
    assert_eq!(first(&rec).as_deref(), Some("pro/C/c.mp4"));
}

// ------------------------------------------------------------ REC_DEBUG

#[test]
fn explain_names_each_family_and_the_strongest_shared_feature() {
    let mut files = vec![
        f("pro/A/q.mp4").tags(&["common", "rare"]),
        f("pro/A/a.mp4").tags(&["common", "rare"]),
        f("pro/B/b.mp4").tags(&["common"]),
        f("pro/C/c.mp4").tags(&["common"]),
    ];
    files.extend(filler(4));
    let w = World::new(files);
    w.ids.set("pro/A/q.mp4", 1);
    w.ids.set("pro/A/a.mp4", 2);
    w.ids.set("pro/C/c.mp4", 3);
    w.sigs.set(
        Kind::Video,
        &[(1, visual(1)), (2, visual(1)), (3, visual(4))],
    );
    let picks = w.rec.more_like_this("pro/A/q.mp4", None);
    let why = w.rec.explain_like("pro/A/q.mp4", &picks);
    assert_eq!(why.len(), picks.len(), "every pick has a reason");

    let a = &why["pro/A/a.mp4"];
    assert!(a.families.metadata.is_some_and(|m| m > 0.99));
    assert!(a.families.signatures.visual.is_some_and(|v| v > 0.99));
    assert_eq!(a.families.signatures.audio, None, "no audio either side");
    assert!(
        (a.score - a.families.blend(&Weights::default()).unwrap()).abs() < 1e-6,
        "the score is the blend"
    );
    // Both tags and the studio are shared. The rare tag beats the common
    // one (IDF) and the studio, which is as rare but weighs 0.7.
    assert_eq!(
        a.strongest,
        Some(explain::Strongest::Feature {
            field: metadata::Field::Tag,
            text: "rare".into(),
        })
    );
    let b = &why["pro/B/b.mp4"];
    assert_eq!(
        b.strongest,
        Some(explain::Strongest::Feature {
            field: metadata::Field::Tag,
            text: "common".into(),
        })
    );
    assert_eq!(b.families.signatures.visual, None, "b has no signature");
    // Only explained files the recommender knows.
    assert!(w.rec.explain_like("pro/nope.mp4", &picks).is_empty());
    assert!(
        w.rec
            .explain_like("pro/A/q.mp4", &[Arc::from("pro/nope.mp4")])
            .is_empty()
    );
}

// ------------------------------------------------------------- config

#[test]
fn config_reads_both_weight_lists() {
    let c = Config::from_vars(&crate::settings::Vars::from_fn(|v| match v {
        "REC_FAMILY_WEIGHTS" => Some("1,0,0".into()),
        "REC_FIELD_WEIGHTS" => Some("1,2,3,4,5,6".into()),
        _ => None,
    }))
    .unwrap();
    assert_eq!(c.families, Weights::from_families(1.0, 0.0, 0.0));
    assert_eq!(c.fields, FieldWeights([1.0, 2.0, 3.0, 4.0, 5.0, 6.0]));
    assert_eq!(
        Config::from_vars(&crate::settings::Vars::from_fn(|_| None)).unwrap(),
        Config::default()
    );
    let bad = Config::from_vars(&crate::settings::Vars::from_fn(|v| {
        (v == "REC_FIELD_WEIGHTS").then(|| "1,1".into())
    }))
    .unwrap_err();
    assert_eq!(bad.var, "REC_FIELD_WEIGHTS");
}

#[test]
fn config_reads_the_debug_switch() {
    let debug = |v: &str| {
        let v = v.to_owned();
        Config::from_vars(&crate::settings::Vars::from_fn(move |var| {
            (var == "REC_DEBUG").then(|| v.clone())
        }))
        .map(|c| c.debug)
    };
    assert!(!Config::default().debug, "off unless asked for");
    for on in ["on", "1", "TRUE", " yes "] {
        assert_eq!(debug(on), Ok(true), "{on:?}");
    }
    for off in ["off", "0", "false", "no", ""] {
        assert_eq!(debug(off), Ok(false), "{off:?}");
    }
    assert_eq!(debug("maybe").unwrap_err().var, "REC_DEBUG");
}

// ---------------------------------------------------------- properties

/// A generated file: studio, tags, performers and title words, as indices.
type Gen = (u8, Vec<u8>, Vec<u8>, Vec<u8>);

fn arb_file() -> impl Strategy<Value = Gen> {
    (
        0u8..3,
        prop::collection::vec(0u8..6, 0..4),
        prop::collection::vec(0u8..4, 0..3),
        prop::collection::vec(0u8..8, 0..6),
    )
}

fn corpus_of(files: &[Gen]) -> Vec<(FileId, Option<FileRecord>)> {
    const TAGS: [&str; 6] = ["a", "b", "c", "d", "e", "f"];
    const PEOPLE: [&str; 4] = ["Ann", "Bo", "Cy", "Di"];
    const WORDS: [&str; 8] = ["sun", "sea", "bed", "car", "red", "big", "hot", "wet"];
    const STUDIOS: [&str; 3] = ["S1", "S2", "S3"];
    (0u32..)
        .zip(files)
        .map(|(i, (studio, tags, people, words))| {
            let rel: &'static str =
                Box::leak(format!("pro/{}/{i}.mp4", STUDIOS[*studio as usize]).into_boxed_str());
            let title: String = words
                .iter()
                .map(|w| WORDS[*w as usize])
                .collect::<Vec<_>>()
                .join(" ");
            let file = F {
                rel,
                title: Some(Box::leak(title.into_boxed_str())),
                tags: tags.iter().map(|t| TAGS[*t as usize]).collect(),
                performers: people.iter().map(|p| PEOPLE[*p as usize]).collect(),
                ..F::default()
            };
            (FileId(i), Some(file.record()))
        })
        .collect()
}

proptest! {
    /// Cosines are in [0, 1] and the same both ways round.
    #[test]
    fn similarity_is_bounded_and_symmetric(files in prop::collection::vec(arb_file(), 2..24)) {
        let mut c = Corpus::new(FieldWeights::default());
        c.apply(corpus_of(&files));
        let n = files.len() as u32;
        let sims: Vec<_> = (0..n).map(|i| c.vectors.similar(FileId(i))).collect();
        for a in 0..n {
            for (&b, &s) in &sims[a as usize] {
                prop_assert!((0.0..=1.0).contains(&s));
                let back = sims[b.0 as usize].get(&FileId(a)).copied().unwrap_or(0.0);
                prop_assert!((s - back).abs() < 1e-5, "{a}->{b:?} {s} vs {back}");
            }
        }
    }

    /// Applying the library in batches, with edits and removals on the way,
    /// ends where loading it once does.
    #[test]
    fn incremental_updates_match_a_fresh_build(
        files in prop::collection::vec(arb_file(), 2..20),
        edits in prop::collection::vec(arb_file(), 0..20),
        split in 0usize..20,
    ) {
        let all = corpus_of(&files);
        let split = split.min(all.len());
        let mut inc = Corpus::new(FieldWeights::default());
        inc.apply(all[..split].iter().cloned());
        // Edit then restore, remove then restore.
        let edited = corpus_of(&edits);
        inc.apply(edited.iter().filter(|(id, _)| (id.0 as usize) < split).cloned());
        inc.apply(all[..split].iter().map(|(id, _)| (*id, None)).step_by(2));
        inc.apply(all.iter().cloned());

        let mut fresh = Corpus::new(FieldWeights::default());
        fresh.apply(all.iter().cloned());
        for i in 0..all.len() as u32 {
            let (a, b) = (inc.vectors.similar(FileId(i)), fresh.vectors.similar(FileId(i)));
            prop_assert_eq!(a.len(), b.len());
            for (k, v) in &a {
                prop_assert!((v - b[k]).abs() < 1e-5);
            }
        }
    }
}
