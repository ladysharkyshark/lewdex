//! Regression benchmarks: encode and decode a library-sized snapshot and log.
//!
//! Run with `cargo bench -p vaultfile` and compare against the same command
//! on `main`. Inputs are built deterministically, so numbers are comparable
//! across commits. Disk writes are left out on purpose: `fsync` time says
//! more about the machine than about this crate.

use std::{collections::BTreeMap, hint::black_box, sync::LazyLock};

use divan::{Bencher, counter::BytesCount};
use serde::{Deserialize, Serialize};
use vaultfile::{Store, log, snapshot};

fn main() {
    divan::main();
}

/// Shaped like a metadata store record: strings, options, nested lists, maps.
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    rel: String,
    mtime_ns: i64,
    size: u64,
    title: Option<String>,
    performers: Vec<String>,
    tags: Vec<String>,
    duration_secs: Option<f64>,
    streams: Vec<(String, Option<u32>, Option<u32>)>,
    extra: BTreeMap<String, String>,
}

fn record(i: u64) -> Record {
    Record {
        rel: format!("media/pro/Studio {}/Scene {i:06}.mkv", i % 97),
        mtime_ns: 1_734_567_890_000_000_000_i64.wrapping_add_unsigned(i),
        size: 1_000_000_u64.wrapping_mul(i % 4096),
        title: (!i.is_multiple_of(3)).then(|| format!("A title for scene number {i}")),
        performers: vec![format!("Performer {}", i % 211), "Someone Else".into()],
        tags: vec![
            "tag one".into(),
            "tag two".into(),
            format!("tag {}", i % 50),
        ],
        duration_secs: Some(1234.5),
        streams: vec![
            ("h264".into(), Some(1920), Some(1080)),
            ("aac".into(), None, None),
        ],
        extra: BTreeMap::from([("encoder".into(), "libx264".into())]),
    }
}

const STORE: Store = Store::new(*b"PVBENCH\0", 1);
/// 50,000 records: a large library.
static RECORDS: LazyLock<Vec<Record>> = LazyLock::new(|| (0..50_000).map(record).collect());
static SNAPSHOT: LazyLock<Vec<u8>> =
    LazyLock::new(|| snapshot::encode(&STORE, &*RECORDS).unwrap_or_default());
static LOG: LazyLock<Vec<u8>> =
    LazyLock::new(|| log::encode(&STORE, &*RECORDS).unwrap_or_default());

mod snapshots {
    use super::*;

    #[divan::bench]
    fn encode_50k(b: Bencher<'_, '_>) {
        b.counter(BytesCount::new(SNAPSHOT.len()))
            .bench(|| snapshot::encode(&STORE, black_box(&*RECORDS)));
    }

    #[divan::bench]
    fn decode_50k(b: Bencher<'_, '_>) {
        b.counter(BytesCount::new(SNAPSHOT.len()))
            .bench(|| snapshot::decode::<Vec<Record>>(&STORE, black_box(&SNAPSHOT)));
    }
}

mod logs {
    use super::*;

    #[divan::bench]
    fn encode_50k(b: Bencher<'_, '_>) {
        b.counter(BytesCount::new(LOG.len()))
            .bench(|| log::encode(&STORE, black_box(&*RECORDS)));
    }

    #[divan::bench]
    fn decode_50k(b: Bencher<'_, '_>) {
        b.counter(BytesCount::new(LOG.len()))
            .bench(|| log::decode::<Record>(&STORE, black_box(&LOG)));
    }

    /// One frame, as a single append writes it.
    #[divan::bench]
    fn encode_frame(b: Bencher<'_, '_>) {
        let r = record(1);
        let mut out = Vec::new();
        b.bench_local(|| {
            out.clear();
            log::encode_frame(black_box(&r), &mut out)
        });
    }
}
