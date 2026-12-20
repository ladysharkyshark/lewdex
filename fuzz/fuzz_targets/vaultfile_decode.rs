//! Both decoders on arbitrary bytes: errors are fine, panics, huge
//! allocations and a `valid_len` past the end of the file are not.
//!
//! Most random inputs die at the header or the check, so the bytes are also
//! tried behind a valid header, and as a snapshot body with a valid check,
//! to reach the frame parser and postcard.
#![no_main]

use std::collections::BTreeMap;

use libfuzzer_sys::fuzz_target;
use serde::Deserialize;
use vaultfile::{HEADER_LEN, Store, log, snapshot};
use xxhash_rust::xxh3::xxh3_64;

const STORE: Store = Store::new(*b"PVFUZZ\0\0", 1);

#[derive(Debug, Deserialize)]
#[expect(dead_code, reason = "only decoded")]
enum Entry {
    Seen {
        rel: String,
        stamp: Option<(i64, u64)>,
    },
    Gone(String),
    Facts(BTreeMap<String, Vec<f64>>),
    Borrowed(Vec<u8>, bool, char),
}

fn check_log(file: &[u8]) {
    if let Ok(d) = log::decode::<Entry>(&STORE, file) {
        assert!(d.valid_len <= file.len() as u64);
        assert!(d.valid_len >= HEADER_LEN as u64);
    }
}

fuzz_target!(|data: &[u8]| {
    let _ = snapshot::decode::<Vec<Entry>>(&STORE, data);
    check_log(data);

    let mut file = log::encode::<()>(&STORE, []).unwrap_or_default();
    file.extend_from_slice(data);
    check_log(&file);

    let mut snap = snapshot::encode(&STORE, &()).unwrap_or_default();
    snap.truncate(HEADER_LEN);
    snap.extend_from_slice(data);
    let check = xxh3_64(&snap);
    snap.extend_from_slice(&check.to_le_bytes());
    let _ = snapshot::decode::<Vec<Entry>>(&STORE, &snap);
});
