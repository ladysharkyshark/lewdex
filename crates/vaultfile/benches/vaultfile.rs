//! Regression benchmarks: encode and decode a library-sized snapshot and log.
//!
//! Run `cargo bench -p vaultfile -- --save-baseline main` on main, then
//! `cargo bench -p vaultfile -- --baseline main` on a branch to compare.
//! Disk writes are left out on purpose: `fsync` time says more about the
//! machine than about this crate.

use std::{collections::BTreeMap, hint::black_box};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use serde::{Deserialize, Serialize};
use vaultfile::{Store, log, snapshot};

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
const SIZES: [u64; 2] = [1_000, 50_000];

fn snapshots(c: &mut Criterion) {
    let mut g = c.benchmark_group("snapshot");
    for n in SIZES {
        let records: Vec<Record> = (0..n).map(record).collect();
        let file = snapshot::encode(&STORE, &records).unwrap_or_default();
        g.throughput(Throughput::Bytes(file.len() as u64));
        g.bench_with_input(BenchmarkId::new("encode", n), &records, |b, r| {
            b.iter(|| snapshot::encode(&STORE, black_box(r)));
        });
        g.bench_with_input(BenchmarkId::new("decode", n), &file, |b, f| {
            b.iter(|| snapshot::decode::<Vec<Record>>(&STORE, black_box(f)));
        });
    }
    g.finish();
}

fn logs(c: &mut Criterion) {
    let mut g = c.benchmark_group("log");
    for n in SIZES {
        let records: Vec<Record> = (0..n).map(record).collect();
        let file = log::encode(&STORE, &records).unwrap_or_default();
        g.throughput(Throughput::Bytes(file.len() as u64));
        g.bench_with_input(BenchmarkId::new("encode", n), &records, |b, r| {
            b.iter(|| log::encode(&STORE, black_box(r)));
        });
        g.bench_with_input(BenchmarkId::new("decode", n), &file, |b, f| {
            b.iter(|| log::decode::<Record>(&STORE, black_box(f)));
        });
    }
    g.finish();
}

criterion_group!(benches, snapshots, logs);
criterion_main!(benches);
