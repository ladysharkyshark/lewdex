//! Reading and writing real files: atomic replacement, permissions, opening,
//! appending to and repairing logs.

use std::{
    fs::{self, OpenOptions},
    io::Write as _,
    os::unix::fs::PermissionsExt as _,
    path::Path,
};

use vaultfile::{
    Error, PRIVATE, READABLE, Store, TEMP_PREFIX,
    log::{self, Tail},
    snapshot, write_atomic,
};

const STORE: Store = Store::new(*b"PVFILES\0", 1);

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn leftovers(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with(TEMP_PREFIX))
        .collect()
}

#[test]
fn write_atomic_replaces_the_file_with_the_given_mode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    write_atomic(&path, b"one", PRIVATE).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"one");
    assert_eq!(mode(&path), 0o600);
    write_atomic(&path, b"two", READABLE).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"two");
    assert_eq!(mode(&path), 0o644);
    assert!(leftovers(dir.path()).is_empty());
}

#[test]
fn write_atomic_into_a_missing_directory_fails_and_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let err = write_atomic(dir.path().join("nope/f"), b"x", PRIVATE).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn a_missing_snapshot_reads_as_none() {
    let dir = tempfile::tempdir().unwrap();
    let got: Option<u32> = snapshot::read(dir.path().join("none"), &STORE).unwrap();
    assert_eq!(got, None);
}

#[test]
fn snapshots_round_trip_through_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snap");
    let value = vec![("a".to_owned(), 1_u64), ("b".to_owned(), u64::MAX)];
    let len = snapshot::write(&path, &STORE, &value, PRIVATE).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), len as u64);
    assert_eq!(mode(&path), 0o600);
    let back: Option<Vec<(String, u64)>> = snapshot::read(&path, &STORE).unwrap();
    assert_eq!(back, Some(value));
}

#[test]
fn a_snapshot_of_another_version_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("snap");
    snapshot::write(&path, &STORE, &1_u8, PRIVATE).unwrap();
    let newer = Store::new(STORE.magic, 2);
    assert!(matches!(
        snapshot::read::<u8>(&path, &newer),
        Err(Error::Version { found: 1, want: 2 })
    ));
}

#[test]
fn opening_a_missing_log_creates_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let opened = log::open::<u32>(&path, &STORE, PRIVATE).unwrap();
    assert!(opened.entries.is_empty());
    assert_eq!(opened.tail, Tail::Clean);
    assert_eq!(opened.appender.len(), 16);
    assert_eq!(fs::metadata(&path).unwrap().len(), 16);
    assert_eq!(mode(&path), 0o600);
}

#[test]
fn appended_frames_survive_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let mut a = log::open::<String>(&path, &STORE, PRIVATE)
        .unwrap()
        .appender;
    a.push(&"one".to_owned()).unwrap();
    assert_eq!(
        a.push_all(&["two".to_owned(), "three".to_owned()]).unwrap(),
        2
    );
    assert_eq!(a.push_all([]).unwrap(), 0);
    assert_eq!(a.len(), fs::metadata(&path).unwrap().len());
    drop(a);

    let opened = log::open::<String>(&path, &STORE, PRIVATE).unwrap();
    assert_eq!(opened.entries, ["one", "two", "three"]);
    assert_eq!(opened.tail, Tail::Clean);
}

#[test]
fn a_torn_append_is_cut_off_and_later_appends_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let mut a = log::open::<u32>(&path, &STORE, PRIVATE).unwrap().appender;
    a.push_all(&[1_u32, 2]).unwrap();
    let good = a.len();
    drop(a);
    // A crash half way through a frame: its length and part of its body.
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&[5, 0, 0, 0, 0xAA])
        .unwrap();

    let opened = log::open::<u32>(&path, &STORE, PRIVATE).unwrap();
    assert_eq!(opened.entries, [1, 2]);
    assert_eq!(opened.tail, Tail::Truncated);
    assert_eq!(fs::metadata(&path).unwrap().len(), good, "cut back");
    let mut a = opened.appender;
    a.push(&3_u32).unwrap();
    drop(a);

    let opened = log::open::<u32>(&path, &STORE, PRIVATE).unwrap();
    assert_eq!(opened.entries, [1, 2, 3]);
    assert_eq!(opened.tail, Tail::Clean);
}

#[test]
fn zeroes_after_a_crash_are_cut_off() {
    // Some filesystems can leave a file longer than what was written, padded
    // with zeroes, after a crash.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let mut a = log::open::<u32>(&path, &STORE, PRIVATE).unwrap().appender;
    a.push(&9_u32).unwrap();
    let good = a.len();
    drop(a);
    let f = OpenOptions::new().write(true).open(&path).unwrap();
    f.set_len(good + 4096).unwrap();
    drop(f);

    let opened = log::open::<u32>(&path, &STORE, PRIVATE).unwrap();
    assert_eq!(opened.entries, [9]);
    assert!(matches!(opened.tail, Tail::Damaged(_)));
    assert_eq!(fs::metadata(&path).unwrap().len(), good);
}

#[test]
fn a_log_with_a_bad_header_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    fs::write(&path, b"not a vault file at all").unwrap();
    assert!(matches!(
        log::open::<u32>(&path, &STORE, PRIVATE),
        Err(Error::Magic { .. })
    ));
    assert_eq!(fs::read(&path).unwrap(), b"not a vault file at all");
}

#[test]
fn rewrite_replaces_and_clears_a_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let mut a = log::open::<u32>(&path, &STORE, PRIVATE).unwrap().appender;
    a.push_all(&[1_u32, 2, 3]).unwrap();
    drop(a);

    let mut a = log::rewrite(&path, &STORE, PRIVATE, &[2_u32]).unwrap();
    a.push(&4_u32).unwrap();
    drop(a);
    assert_eq!(
        log::open::<u32>(&path, &STORE, PRIVATE).unwrap().entries,
        [2, 4]
    );

    let a = log::rewrite::<u32>(&path, &STORE, PRIVATE, []).unwrap();
    assert_eq!(a.len(), 16);
    drop(a);
    assert!(
        log::open::<u32>(&path, &STORE, PRIVATE)
            .unwrap()
            .entries
            .is_empty()
    );
    assert!(leftovers(dir.path()).is_empty());
}

#[test]
fn rewrite_can_start_over_on_a_file_with_a_bad_header() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    fs::write(&path, b"junk").unwrap();
    drop(log::rewrite::<u32>(&path, &STORE, PRIVATE, []).unwrap());
    assert!(log::open::<u32>(&path, &STORE, PRIVATE).is_ok());
}

#[test]
fn an_encoding_error_writes_nothing() {
    // Postcard can't encode a sequence of unknown length.
    struct Unsized;
    impl serde::Serialize for Unsized {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeSeq as _;
            s.serialize_seq(None)?.end()
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let mut a = log::rewrite::<Unsized>(&path, &STORE, PRIVATE, []).unwrap();
    assert!(matches!(a.push(&Unsized), Err(Error::Encode(_))));
    assert_eq!(a.len(), 16);
    assert_eq!(fs::metadata(&path).unwrap().len(), 16);
    assert!(matches!(
        snapshot::encode(&STORE, &Unsized),
        Err(Error::Encode(_))
    ));
}

#[test]
fn scratch_files_go_away_unless_persisted_and_remove_temps_sweeps_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let dropped = vaultfile::scratch(dir.path(), ".webp").unwrap();
    assert!(
        dropped
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with(".webp")
    );
    drop(dropped);
    assert!(leftovers(dir.path()).is_empty());

    let kept = vaultfile::scratch(dir.path(), "").unwrap();
    fs::write(&kept, b"made elsewhere").unwrap();
    vaultfile::persist(kept, dir.path().join("out")).unwrap();
    assert_eq!(fs::read(dir.path().join("out")).unwrap(), b"made elsewhere");
    assert!(leftovers(dir.path()).is_empty());

    // What a crash leaves, at any depth; everything else stays.
    let deep = dir.path().join("a/b");
    fs::create_dir_all(&deep).unwrap();
    for d in [dir.path(), &deep] {
        fs::write(d.join(format!("{TEMP_PREFIX}x")), b"").unwrap();
        fs::write(d.join("keep"), b"").unwrap();
    }
    assert_eq!(vaultfile::remove_temps(dir.path()).unwrap(), 2);
    assert!(leftovers(dir.path()).is_empty() && leftovers(&deep).is_empty());
    assert!(dir.path().join("keep").exists() && deep.join("keep").exists());
    assert_eq!(
        vaultfile::remove_temps(dir.path().join("missing")).unwrap(),
        0
    );
}
