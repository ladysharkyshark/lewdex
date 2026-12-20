use std::collections::HashSet;

use mediasig::{ContainerStats, Family};

use vaultfile::{log, snapshot};

use super::*;
use crate::testutil::scratch;

fn id(n: u8) -> MediaId {
    MediaId([n; 16])
}

/// A signature with only the container family, distinct per `n`.
fn sig(n: u8) -> Signature {
    let mut c = ContainerStats::new();
    c.geometry(100 + u32::from(n), 100, 30.0, f64::from(n) * 10.0);
    let mut s = Signature::EMPTY;
    s.set_container(&c);
    s
}

fn all_live() -> Live {
    Arc::new(|_| true)
}

fn live_set(ids: &[u8]) -> Live {
    let set: HashSet<MediaId> = ids.iter().map(|&n| id(n)).collect();
    Arc::new(move |i| set.contains(&i))
}

const T0: SystemTime = SystemTime::UNIX_EPOCH;
fn at(h: u64) -> SystemTime {
    T0 + Duration::from_secs(1_000_000 + h * 3600)
}

fn open(dir: &Path, live: Live, now: SystemTime) -> FeatureStore {
    FeatureStore::open(dir, live, true, now).unwrap()
}

#[test]
fn empty_dir_starts_empty_and_writes_no_snapshot() {
    let tmp = scratch();
    let s = open(tmp.path(), all_live(), at(0));
    assert_eq!(s.len(), 0);
    assert!(s.snapshot(Kind::Video).is_none());
    assert!(!tmp.path().join(SNAPSHOT_FILE).exists());
}

#[test]
fn signatures_survive_a_restart_through_the_log() {
    let tmp = scratch();
    let s = open(tmp.path(), all_live(), at(0));
    s.put(id(1), Kind::Video, sig(1));
    s.put(id(2), Kind::Photo, sig(2));
    drop(s);
    let s = open(tmp.path(), all_live(), at(0));
    assert_eq!(s.get(id(1)), Some((Kind::Video, sig(1))));
    assert_eq!(s.get(id(2)), Some((Kind::Photo, sig(2))));
    assert_eq!(s.len(), 2);
}

#[test]
fn startup_folds_the_log_once_and_runtime_only_appends() {
    let tmp = scratch();
    let (snap, log) = (tmp.path().join(SNAPSHOT_FILE), tmp.path().join(LOG_FILE));
    let s = open(tmp.path(), all_live(), at(0));
    s.put(id(1), Kind::Video, sig(1));
    s.put(id(2), Kind::Video, sig(2));
    // Runtime writes go to the log only.
    assert!(!snap.exists());
    let logged = std::fs::metadata(&log).unwrap().len();
    assert!(logged > 2 * SIGNATURE_LEN as u64);
    drop(s);

    // Restart with entries in the log: they're folded into the snapshot and
    // the log is emptied (header only).
    let s = open(tmp.path(), all_live(), at(0));
    assert!(snap.exists());
    assert_eq!(std::fs::metadata(&log).unwrap().len(), 16);
    let snap_bytes = std::fs::read(&snap).unwrap();
    s.put(id(3), Kind::Video, sig(3));
    // The snapshot isn't touched at runtime.
    assert_eq!(std::fs::read(&snap).unwrap(), snap_bytes);
    drop(s);

    // A restart with an empty log rewrites nothing.
    let s = open(tmp.path(), all_live(), at(0));
    drop(s);
    let s = open(tmp.path(), all_live(), at(0));
    let modified = std::fs::metadata(&snap).unwrap().modified().unwrap();
    drop(s);
    let _ = open(tmp.path(), all_live(), at(0));
    assert_eq!(
        std::fs::metadata(&snap).unwrap().modified().unwrap(),
        modified
    );
    assert_eq!(open(tmp.path(), all_live(), at(0)).len(), 3);
}

#[test]
fn folding_drops_ids_no_longer_in_the_library() {
    let tmp = scratch();
    let s = open(tmp.path(), all_live(), at(0));
    s.put(id(1), Kind::Video, sig(1));
    s.put(id(2), Kind::Video, sig(2));
    drop(s);
    let s = open(tmp.path(), live_set(&[2]), at(0));
    assert!(!s.has(id(1)) && s.has(id(2)));
}

#[test]
fn without_prune_nothing_is_dropped_for_not_being_live() {
    let tmp = scratch();
    let s = open(tmp.path(), all_live(), at(0));
    s.put(id(1), Kind::Video, sig(1));
    drop(s);
    let s = FeatureStore::open(tmp.path(), live_set(&[]), false, at(0)).unwrap();
    assert!(s.has(id(1)));
}

#[test]
fn failures_are_remembered_for_a_day_across_restarts() {
    let tmp = scratch();
    let s = open(tmp.path(), all_live(), at(0));
    s.fail(id(1), at(0));
    assert!(s.failed_recently(id(1), at(23)));
    assert!(!s.failed_recently(id(1), at(24)));
    assert_eq!(s.failures(at(1)), 1);
    drop(s);
    let s = open(tmp.path(), all_live(), at(1));
    assert!(s.failed_recently(id(1), at(2)));
    drop(s);
    // A fold a day later forgets it.
    let s = open(tmp.path(), all_live(), at(1));
    s.fail(id(2), at(10));
    drop(s);
    let s = open(tmp.path(), all_live(), at(25));
    assert!(!s.failed_recently(id(1), at(1)));
    assert!(s.failed_recently(id(2), at(11)));
}

#[test]
fn a_later_success_clears_a_failure_and_vice_versa() {
    let tmp = scratch();
    let s = open(tmp.path(), all_live(), at(0));
    s.fail(id(1), at(0));
    s.put(id(1), Kind::Photo, sig(1));
    assert!(!s.failed_recently(id(1), at(0)) && s.has(id(1)));
    drop(s);
    let s = open(tmp.path(), all_live(), at(0));
    assert!(!s.failed_recently(id(1), at(0)) && s.has(id(1)));
    s.forget_failures();
}

#[test]
fn forget_failures_retries_everything() {
    let tmp = scratch();
    let s = open(tmp.path(), all_live(), at(0));
    s.fail(id(1), at(0));
    s.forget_failures();
    assert!(!s.failed_recently(id(1), at(0)));
}

#[test]
fn a_store_from_another_version_is_ignored() {
    let tmp = scratch();
    let old = Store::new(STORE.magic, STORE.version + 1);
    let entries = vec![Entry::Signature {
        id: [1; 16],
        kind: Kind::Video,
        sig: *sig(1).as_bytes(),
    }];
    snapshot::write(tmp.path().join(SNAPSHOT_FILE), &old, &entries, 0o600).unwrap();
    drop(log::rewrite(tmp.path().join(LOG_FILE), &old, 0o600, entries.iter()).unwrap());
    let s = open(tmp.path(), all_live(), at(0));
    assert_eq!(s.len(), 0);
    // Both files are replaced with this version's, so appends work.
    s.put(id(2), Kind::Video, sig(2));
    drop(s);
    assert!(open(tmp.path(), all_live(), at(0)).has(id(2)));
}

#[test]
fn a_damaged_log_tail_keeps_the_good_frames() {
    let tmp = scratch();
    let s = open(tmp.path(), all_live(), at(0));
    s.put(id(1), Kind::Video, sig(1));
    s.put(id(2), Kind::Video, sig(2));
    drop(s);
    let log = tmp.path().join(LOG_FILE);
    let mut bytes = std::fs::read(&log).unwrap();
    bytes.truncate(bytes.len() - 3);
    std::fs::write(&log, bytes).unwrap();
    let s = open(tmp.path(), all_live(), at(0));
    assert!(s.has(id(1)) && !s.has(id(2)));
}

#[test]
fn snapshots_split_by_kind_and_follow_publish() {
    let tmp = scratch();
    let s = open(tmp.path(), all_live(), at(0));
    let g0 = s.generation();
    assert!(!s.publish(), "nothing changed");
    assert_eq!(s.generation(), g0);

    s.put(id(1), Kind::Video, sig(1));
    let before = s.snapshot(Kind::Video).unwrap();
    s.put(id(2), Kind::Video, sig(2));
    s.put(id(3), Kind::Photo, sig(3));
    // Readers keep the set they have until a publish.
    assert!(Arc::ptr_eq(&before, &s.snapshot(Kind::Video).unwrap()));
    assert_eq!(before.index.len(), 1);
    assert!(s.publish());
    let g1 = s.generation();
    assert!(g1 > g0);

    let videos = s.snapshot(Kind::Video).unwrap();
    assert_eq!(videos.index.len(), 2);
    assert_eq!(videos.row_of.len(), 2);
    let row = videos.row_of[&id(2)] as usize;
    assert_eq!(videos.index.signatures()[row], sig(2));
    let photos = s.snapshot(Kind::Photo).unwrap();
    assert_eq!(photos.index.len(), 1);
    assert!(photos.row_of.contains_key(&id(3)));
    // Cached until something changes.
    assert!(Arc::ptr_eq(&videos, &s.snapshot(Kind::Video).unwrap()));
    assert!(photos.index.signatures()[0].has(Family::Container));

    s.put(id(4), Kind::Video, sig(4));
    s.publish();
    assert!(s.generation() > g1);
    assert_eq!(s.snapshot(Kind::Video).unwrap().index.len(), 3);
}

#[test]
fn snapshots_leave_out_ids_not_in_the_library() {
    let tmp = scratch();
    let s = open(tmp.path(), live_set(&[1]), at(0));
    s.put(id(1), Kind::Video, sig(1));
    s.put(id(2), Kind::Video, sig(2));
    s.publish();
    let set = s.snapshot(Kind::Video).unwrap();
    assert_eq!(set.index.len(), 1);
    assert!(set.row_of.contains_key(&id(1)));
}

#[test]
fn entry_encoding_is_compact() {
    let mut buf = Vec::new();
    log::encode_frame(
        &Entry::Signature {
            id: [1; 16],
            kind: Kind::Video,
            sig: [9; SIGNATURE_LEN],
        },
        &mut buf,
    )
    .unwrap();
    // len + variant + id + kind + byte-string length + bytes + check.
    assert_eq!(buf.len(), 4 + 1 + 16 + 1 + 2 + SIGNATURE_LEN + 4);
}
