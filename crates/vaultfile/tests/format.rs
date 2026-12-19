//! Pins every rule of the format specification (crate docs, *Format*) to
//! literal bytes. If one of these fails, the format changed: that needs a new
//! `REVISION`, not a new expected value.

use vaultfile::{
    Error, HEADER_LEN, Kind, MAX_FRAME, REVISION, Store,
    log::{self, Damage, Tail},
    snapshot,
};
use xxhash_rust::xxh3::xxh3_64;

const STORE: Store = Store::new(*b"PVTEST\0\0", 3);

/// `(7u8, "hi")` as a snapshot of `STORE`.
const SNAPSHOT: [u8; 28] = [
    b'P', b'V', b'T', b'E', b'S', b'T', 0, 0, // magic
    0x01, 0x00, // rev 1
    0x01, // type: snapshot
    0x00, // reserved
    0x03, 0x00, 0x00, 0x00, // version 3
    0x07, 0x02, b'h', b'i', // body: postcard (7u8, "hi")
    0x78, 0xf8, 0x7f, 0xe9, 0xda, 0x37, 0x92, 0xb3, // XXH3-64 of all the above
];

/// `(7u8, "hi")` then `(1u8, "")` as a log of `STORE`.
const LOG: [u8; 38] = [
    b'P', b'V', b'T', b'E', b'S', b'T', 0, 0, // magic
    0x01, 0x00, // rev 1
    0x02, // type: log
    0x00, // reserved
    0x03, 0x00, 0x00, 0x00, // version 3
    0x04, 0x00, 0x00, 0x00, // frame 0: len 4
    0x07, 0x02, b'h', b'i', //          body
    0xcb, 0xd3, 0xe0, 0x07, //          check
    0x02, 0x00, 0x00, 0x00, // frame 1: len 2
    0x01, 0x00, //                      body
    0xd0, 0x05, 0x11, 0x62, //          check
];

type Pair = (u8, String);

fn pairs() -> Vec<Pair> {
    vec![(7, "hi".into()), (1, String::new())]
}

#[test]
fn revision_and_limits_are_what_the_spec_says() {
    assert_eq!(REVISION, 1);
    assert_eq!(HEADER_LEN, 16);
    assert_eq!(MAX_FRAME, 16 * 1024 * 1024);
    assert_eq!(Kind::Snapshot.byte(), 1);
    assert_eq!(Kind::Log.byte(), 2);
    assert_eq!(snapshot::OVERHEAD, 24);
    assert_eq!(log::FRAME_OVERHEAD, 8);
}

#[test]
fn a_snapshot_is_header_body_check() {
    assert_eq!(snapshot::encode(&STORE, &(7u8, "hi")).unwrap(), SNAPSHOT);
    let back: (u8, &str) = snapshot::decode(&STORE, &SNAPSHOT).unwrap();
    assert_eq!(back, (7, "hi"));
}

#[test]
fn a_log_is_a_header_and_frames() {
    assert_eq!(log::encode(&STORE, &pairs()).unwrap(), LOG);
    let back = log::decode::<Pair>(&STORE, &LOG).unwrap();
    assert_eq!(back.entries, pairs());
    assert_eq!(back.valid_len, LOG.len() as u64);
    assert_eq!(back.tail, Tail::Clean);
}

#[test]
fn an_empty_log_is_just_the_header() {
    let file = log::encode::<Pair>(&STORE, []).unwrap();
    assert_eq!(file, LOG[..HEADER_LEN]);
    let back = log::decode::<Pair>(&STORE, &file).unwrap();
    assert!(back.entries.is_empty());
    assert_eq!(back.tail, Tail::Clean);
}

/// `file` with byte `i` replaced by `b`.
fn with(file: &[u8], i: usize, b: u8) -> Vec<u8> {
    let mut f = file.to_vec();
    f[i] = b;
    f
}

/// `file` with byte `i` XORed with `mask`.
fn flip(file: &[u8], i: usize, mask: u8) -> Vec<u8> {
    let mut f = file.to_vec();
    f[i] ^= mask;
    f
}

#[test]
fn every_header_field_is_checked_in_order() {
    for (file, kind) in [(&SNAPSHOT[..], Kind::Snapshot), (&LOG[..], Kind::Log)] {
        let read = |f: &[u8]| match kind {
            Kind::Snapshot => snapshot::decode::<Pair>(&STORE, f).map(drop),
            Kind::Log => log::decode::<Pair>(&STORE, f).map(drop),
        };
        assert!(matches!(
            read(&with(file, 0, b'X')),
            Err(Error::Magic { found }) if &found == b"XVTEST\0\0"
        ));
        assert!(matches!(
            read(&with(file, 8, 2)),
            Err(Error::Revision { found: 2 })
        ));
        assert!(matches!(
            read(&with(file, 10, 9)),
            Err(Error::Kind { found: 9, want }) if want == kind
        ));
        assert!(matches!(
            read(&with(file, 11, 1)),
            Err(Error::Reserved { found: 1 })
        ));
        assert!(matches!(
            read(&with(file, 12, 4)),
            Err(Error::Version { found: 4, want: 3 })
        ));
        // Magic wins over everything after it.
        let mut all = with(file, 0, b'X');
        all[8] = 2;
        all[12] = 4;
        assert!(matches!(read(&all), Err(Error::Magic { .. })));
    }
}

#[test]
fn a_snapshot_is_not_a_log_and_back() {
    assert!(matches!(
        log::decode::<Pair>(&STORE, &SNAPSHOT),
        Err(Error::Kind {
            found: 1,
            want: Kind::Log
        })
    ));
    assert!(matches!(
        snapshot::decode::<Pair>(&STORE, &LOG),
        Err(Error::Kind {
            found: 2,
            want: Kind::Snapshot
        })
    ));
}

#[test]
fn files_shorter_than_their_fixed_parts_are_too_short() {
    for n in 0..HEADER_LEN {
        assert!(matches!(
            snapshot::decode::<Pair>(&STORE, &SNAPSHOT[..n]),
            Err(Error::TooShort { len }) if len == n as u64
        ));
        assert!(matches!(
            log::decode::<Pair>(&STORE, &LOG[..n]),
            Err(Error::TooShort { .. })
        ));
    }
    // A header but no room for the check.
    for n in HEADER_LEN..HEADER_LEN + 8 {
        assert!(matches!(
            snapshot::decode::<Pair>(&STORE, &SNAPSHOT[..n]),
            Err(Error::TooShort { .. })
        ));
    }
}

#[test]
fn a_snapshot_with_a_wrong_check_is_refused() {
    for i in HEADER_LEN..SNAPSHOT.len() {
        let bad = flip(&SNAPSHOT, i, 0x01);
        assert!(
            matches!(snapshot::decode::<Pair>(&STORE, &bad), Err(Error::Check)),
            "byte {i}"
        );
    }
}

/// A snapshot of `STORE` with `body`, whatever it holds, and a valid check.
fn raw_snapshot(body: &[u8]) -> Vec<u8> {
    let mut f = SNAPSHOT[..HEADER_LEN].to_vec();
    f.extend_from_slice(body);
    let check = xxh3_64(&f);
    f.extend_from_slice(&check.to_le_bytes());
    f
}

/// A log frame around `body`, whatever it holds, with a valid check.
fn raw_frame(body: &[u8]) -> Vec<u8> {
    let mut f = (body.len() as u32).to_le_bytes().to_vec();
    f.extend_from_slice(body);
    let check = xxh3_64(&f) as u32;
    f.extend_from_slice(&check.to_le_bytes());
    f
}

#[test]
fn the_checks_are_xxh3_64_and_its_low_half() {
    // Reference value from the XXH3 test vectors: the empty input.
    assert_eq!(xxh3_64(b""), 0x2D06_8005_38D3_94C2);
    assert_eq!(raw_snapshot(&SNAPSHOT[16..20]), SNAPSHOT);
    assert_eq!(raw_frame(&LOG[20..24]), LOG[16..28]);
}

#[test]
fn a_snapshot_holds_exactly_one_value() {
    let bad = raw_snapshot(&[0x07, 0x02, b'h', b'i', 0x00]);
    assert!(matches!(
        snapshot::decode::<(u8, &str)>(&STORE, &bad),
        Err(Error::TrailingBytes { count: 1 })
    ));
    let short = raw_snapshot(&[0x07, 0x02, b'h']);
    assert!(matches!(
        snapshot::decode::<(u8, &str)>(&STORE, &short),
        Err(Error::Decode(_))
    ));
}

#[test]
fn a_log_cut_anywhere_keeps_the_frames_before_the_cut() {
    for n in HEADER_LEN..=LOG.len() {
        let back = log::decode::<Pair>(&STORE, &LOG[..n]).unwrap();
        let (want, valid, tail) = match n {
            16 => (0, 16, Tail::Clean),
            17..28 => (0, 16, Tail::Truncated),
            28 => (1, 28, Tail::Clean),
            29..38 => (1, 28, Tail::Truncated),
            _ => (2, 38, Tail::Clean),
        };
        assert_eq!(back.entries, pairs()[..want], "cut at {n}");
        assert_eq!(back.valid_len, valid, "cut at {n}");
        assert_eq!(back.tail, tail, "cut at {n}");
    }
}

#[test]
fn a_damaged_frame_ends_the_log() {
    // Any flipped bit in frame 1 (bytes 28..38) loses frame 1 only.
    for i in 28..LOG.len() {
        let back = log::decode::<Pair>(&STORE, &flip(&LOG, i, 0x80)).unwrap();
        assert_eq!(back.entries, pairs()[..1], "byte {i}");
        assert_eq!(back.valid_len, 28, "byte {i}");
        assert_ne!(back.tail, Tail::Clean, "byte {i}");
    }
    // In frame 0 (bytes 16..28), it loses both.
    for i in 16..28 {
        let back = log::decode::<Pair>(&STORE, &flip(&LOG, i, 0x01)).unwrap();
        assert!(back.entries.is_empty(), "byte {i}");
        assert_eq!(back.valid_len, 16, "byte {i}");
    }
    // A flipped body byte is a check failure.
    assert_eq!(
        log::decode::<Pair>(&STORE, &with(&LOG, 21, 0x00))
            .unwrap()
            .tail,
        Tail::Damaged(Damage::Check)
    );
}

#[test]
fn a_frame_length_over_the_limit_is_damage_not_an_allocation() {
    let mut file = LOG[..HEADER_LEN].to_vec();
    file.extend_from_slice(&(MAX_FRAME + 1).to_le_bytes());
    file.extend_from_slice(&[0; 64]);
    let back = log::decode::<Pair>(&STORE, &file).unwrap();
    assert_eq!(back.tail, Tail::Damaged(Damage::Length(MAX_FRAME + 1)));
    assert_eq!(back.valid_len, 16);

    let mut file = LOG[..HEADER_LEN].to_vec();
    file.extend_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        log::decode::<Pair>(&STORE, &file).unwrap().tail,
        Tail::Damaged(Damage::Length(u32::MAX))
    );
}

#[test]
fn a_frame_at_the_limit_is_fine_and_one_over_is_refused() {
    // Postcard writes a `Vec<u8>` of n bytes as a varint length (4 bytes at
    // this size) and then the bytes.
    let fits = MAX_FRAME as usize - 4;
    let mut out = Vec::new();
    log::encode_frame(&vec![0_u8; fits], &mut out).unwrap();
    assert_eq!(out.len(), MAX_FRAME as usize + log::FRAME_OVERHEAD);
    let mut file = log::encode::<Vec<u8>>(&STORE, []).unwrap();
    file.extend_from_slice(&out);
    let back = log::decode::<Vec<u8>>(&STORE, &file).unwrap();
    assert_eq!(back.entries.len(), 1);
    assert_eq!(back.tail, Tail::Clean);

    let mut out = vec![1, 2, 3];
    assert!(matches!(
        log::encode_frame(&vec![0_u8; fits + 1], &mut out),
        Err(Error::TooLarge { len }) if len == MAX_FRAME as usize + 1
    ));
    assert_eq!(out, [1, 2, 3], "nothing written on error");
}

#[test]
fn a_frame_that_checks_but_does_not_decode_is_damage() {
    // A `Pair` whose string claims 9 bytes but has 1.
    let mut file = log::encode::<Pair>(&STORE, []).unwrap();
    file.extend_from_slice(&raw_frame(&[0x07, 0x09, b'x']));
    let back = log::decode::<Pair>(&STORE, &file).unwrap();
    assert!(matches!(back.tail, Tail::Damaged(Damage::Decode(_))));
    assert_eq!(back.valid_len, 16);

    // A `Pair` with a byte left over.
    let mut file = log::encode::<Pair>(&STORE, []).unwrap();
    file.extend_from_slice(&raw_frame(&[0x07, 0x02, b'h', b'i', 0x00]));
    assert_eq!(
        log::decode::<Pair>(&STORE, &file).unwrap().tail,
        Tail::Damaged(Damage::TrailingBytes(1))
    );
}
