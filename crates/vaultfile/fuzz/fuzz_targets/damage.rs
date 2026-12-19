//! Writes arbitrary entries as a log and a snapshot, damages them, and
//! checks the promises the format makes about damage:
//!
//! * an undamaged file reads back exactly;
//! * a log cut or damaged at byte `i` keeps exactly the frames that end
//!   at or before `i`;
//! * a damaged snapshot is refused.
#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use serde::{Deserialize, Serialize};
use vaultfile::{HEADER_LEN, Store, log, snapshot};

const STORE: Store = Store::new(*b"PVFUZZ\0\0", 2);

#[derive(Arbitrary, Clone, Debug, PartialEq, Serialize, Deserialize)]
enum Entry {
    Seen {
        rel: String,
        stamp: Option<(i64, u64)>,
    },
    Gone(String),
    Tags(Vec<String>),
}

#[derive(Arbitrary, Debug)]
enum Harm {
    None,
    Cut(usize),
    Flip(usize, u8),
}

#[derive(Arbitrary, Debug)]
struct Input {
    entries: Vec<Entry>,
    harm: Harm,
}

fuzz_target!(|input: Input| {
    let Input { entries, harm } = input;

    let mut ends = Vec::new();
    let mut at = HEADER_LEN;
    for e in &entries {
        let mut f = Vec::new();
        log::encode_frame(e, &mut f).unwrap();
        at += f.len();
        ends.push(at);
    }
    let mut file = log::encode(&STORE, &entries).unwrap();
    assert_eq!(file.len(), at);
    let mut snap = snapshot::encode(&STORE, &entries).unwrap();

    let keep = |i: usize| ends.iter().filter(|end| **end <= i).count();
    match harm {
        Harm::None => {
            let d = log::decode::<Entry>(&STORE, &file).unwrap();
            assert_eq!(d.entries, entries);
            assert_eq!(d.tail, log::Tail::Clean);
            assert_eq!(
                snapshot::decode::<Vec<Entry>>(&STORE, &snap).unwrap(),
                entries
            );
        }
        Harm::Cut(n) => {
            let n = HEADER_LEN + n % (file.len() - HEADER_LEN + 1);
            let d = log::decode::<Entry>(&STORE, &file[..n]).unwrap();
            assert_eq!(d.entries[..], entries[..keep(n)]);
            let m = n.min(snap.len().saturating_sub(1));
            assert!(snapshot::decode::<Vec<Entry>>(&STORE, &snap[..m]).is_err());
        }
        Harm::Flip(i, bit) => {
            let mask = 1 << (bit % 8);
            if file.len() > HEADER_LEN {
                let i = HEADER_LEN + i % (file.len() - HEADER_LEN);
                file[i] ^= mask;
                let d = log::decode::<Entry>(&STORE, &file).unwrap();
                assert_eq!(d.entries[..], entries[..keep(i)]);
                assert_ne!(d.tail, log::Tail::Clean);
            }
            let j = i % snap.len();
            snap[j] ^= mask;
            assert!(snapshot::decode::<Vec<Entry>>(&STORE, &snap).is_err());
        }
    }
});
