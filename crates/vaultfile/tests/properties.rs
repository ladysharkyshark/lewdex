//! Properties over arbitrary values and arbitrary damage.

use std::collections::BTreeMap;

use proptest::prelude::*;
use serde::{Deserialize, Serialize};
use vaultfile::{
    HEADER_LEN, Store,
    log::{self, Tail},
    snapshot,
};

const STORE: Store = Store::new(*b"PVPROP\0\0", 7);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Entry {
    Seen {
        rel: String,
        stamp: Option<(i64, u64)>,
    },
    Gone(String),
    Facts(BTreeMap<String, Vec<u32>>),
}

fn entry() -> impl Strategy<Value = Entry> {
    prop_oneof![
        (".{0,40}", any::<Option<(i64, u64)>>())
            .prop_map(|(rel, stamp)| Entry::Seen { rel, stamp }),
        ".{0,40}".prop_map(Entry::Gone),
        prop::collection::btree_map(".{0,8}", prop::collection::vec(any::<u32>(), 0..4), 0..4)
            .prop_map(Entry::Facts),
    ]
}

fn entries() -> impl Strategy<Value = Vec<Entry>> {
    prop::collection::vec(entry(), 0..12)
}

/// Byte offsets where each frame of `file` ends.
fn frame_ends(entries: &[Entry]) -> Vec<usize> {
    let mut ends = vec![];
    let mut at = HEADER_LEN;
    for e in entries {
        let mut f = Vec::new();
        log::encode_frame(e, &mut f).unwrap();
        at += f.len();
        ends.push(at);
    }
    ends
}

proptest! {
    #[test]
    fn snapshots_round_trip(v in entries()) {
        let file = snapshot::encode(&STORE, &v).unwrap();
        prop_assert_eq!(snapshot::decode::<Vec<Entry>>(&STORE, &file).unwrap(), v);
    }

    #[test]
    fn any_flipped_bit_in_a_snapshot_is_refused(v in entries(), at in any::<prop::sample::Index>(), bit in 0..8_u8) {
        let mut file = snapshot::encode(&STORE, &v).unwrap();
        let i = at.index(file.len());
        file[i] ^= 1 << bit;
        prop_assert!(snapshot::decode::<Vec<Entry>>(&STORE, &file).is_err());
    }

    #[test]
    fn any_truncated_snapshot_is_refused(v in entries(), at in any::<prop::sample::Index>()) {
        let file = snapshot::encode(&STORE, &v).unwrap();
        let n = at.index(file.len());
        prop_assert!(snapshot::decode::<Vec<Entry>>(&STORE, &file[..n]).is_err());
    }

    #[test]
    fn logs_round_trip(v in entries()) {
        let file = log::encode(&STORE, &v).unwrap();
        let back = log::decode::<Entry>(&STORE, &file).unwrap();
        prop_assert_eq!(back.tail, Tail::Clean);
        prop_assert_eq!(back.valid_len, file.len() as u64);
        prop_assert_eq!(back.entries, v);
    }

    #[test]
    fn a_cut_log_keeps_exactly_the_whole_frames(v in entries(), at in any::<prop::sample::Index>()) {
        let file = log::encode(&STORE, &v).unwrap();
        let n = HEADER_LEN + at.index(file.len() - HEADER_LEN + 1);
        let back = log::decode::<Entry>(&STORE, &file[..n]).unwrap();
        let whole = frame_ends(&v).iter().filter(|end| **end <= n).count();
        prop_assert_eq!(&back.entries[..], &v[..whole]);
        let clean = n == HEADER_LEN || frame_ends(&v).contains(&n);
        prop_assert_eq!(back.tail == Tail::Clean, clean);
    }

    #[test]
    fn a_flipped_bit_in_frame_k_keeps_frames_before_k(v in entries().prop_filter("non-empty", |v| !v.is_empty()), at in any::<prop::sample::Index>(), bit in 0..8_u8) {
        let mut file = log::encode(&STORE, &v).unwrap();
        let i = HEADER_LEN + at.index(file.len() - HEADER_LEN);
        file[i] ^= 1 << bit;
        let k = frame_ends(&v).iter().filter(|end| **end <= i).count();
        let back = log::decode::<Entry>(&STORE, &file).unwrap();
        prop_assert_eq!(&back.entries[..], &v[..k]);
        prop_assert_ne!(back.tail, Tail::Clean);
    }

    #[test]
    fn decoding_garbage_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..256)) {
        let _ = snapshot::decode::<Vec<Entry>>(&STORE, &bytes);
        let _ = log::decode::<Entry>(&STORE, &bytes);
        // And with a valid log header in front.
        let mut file = log::encode::<Entry>(&STORE, []).unwrap();
        file.extend_from_slice(&bytes);
        let back = log::decode::<Entry>(&STORE, &file).unwrap();
        prop_assert!(back.valid_len as usize <= file.len());
    }
}
