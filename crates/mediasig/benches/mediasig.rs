//! Benchmarks on the standard generated test media in `fixtures/`.
//!
//! Run with `cargo bench -p mediasig`. Whole-pipeline benchmarks report
//! throughput (audio samples, frames, rows per second); the `stage`
//! benchmarks time each step of the pipeline on its own so that the
//! bottleneck is visible. Inputs are generated once per run from fixed seeds,
//! so numbers are comparable across commits.

use std::hint::black_box;
use std::sync::LazyLock;

use divan::Bencher;
use divan::counter::ItemsCount;
use mediasig::internals::{self, MelBank, Onsets, Spectrum};
use mediasig::{
    AudioExtractor, ContainerStats, FRAME_BYTES, Index, SIGNATURE_LEN, Signature, VisualExtractor,
};

#[path = "../fixtures/mod.rs"]
mod fx;

fn main() {
    divan::main();
}

/// 60 s of mixed speech, music, noise and near-silence.
static CLIP: LazyLock<Vec<f32>> = LazyLock::new(|| fx::mixed_clip(60.0));
/// 128 frames of a moving scene: the most a video is sampled at.
static FRAMES: LazyLock<Vec<[u8; FRAME_BYTES]>> = LazyLock::new(|| {
    fx::video(128, 7)
        .into_iter()
        .map(|f| f.try_into().unwrap())
        .collect()
});
/// 100,000 signatures: the size of library the design targets.
static ROWS: LazyLock<Vec<Signature>> = LazyLock::new(|| {
    let mut rng = fx::Rng::new(11);
    (0..100_000)
        .map(|_| {
            let mut b = [0u8; SIGNATURE_LEN];
            for x in &mut b {
                *x = rng.next_u64() as u8;
            }
            Signature::from_bytes(b)
        })
        .collect()
});
static INDEX: LazyLock<Index> = LazyLock::new(|| ROWS.iter().copied().collect());

mod audio {
    use super::*;

    /// A whole 60 s clip through a reused extractor.
    #[divan::bench]
    fn extract_60s(b: Bencher<'_, '_>) {
        let mut a = AudioExtractor::new();
        b.counter(ItemsCount::new(CLIP.len())).bench_local(|| {
            a.reset();
            a.push(black_box(&CLIP));
            let mut sig = Signature::EMPTY;
            sig.set_audio(&a);
            sig
        });
    }

    /// The same, from little-endian bytes in 64 KiB reads as from a pipe.
    #[divan::bench]
    fn extract_60s_from_bytes(b: Bencher<'_, '_>) {
        let bytes = fx::f32le(&CLIP);
        let mut a = AudioExtractor::new();
        b.counter(ItemsCount::new(CLIP.len())).bench_local(|| {
            a.reset();
            for chunk in black_box(&bytes).chunks(65_536) {
                a.push_le_bytes(chunk);
            }
            let mut sig = Signature::EMPTY;
            sig.set_audio(&a);
            sig
        });
    }

    /// Setting up an extractor: FFT plan, filter bank, buffers.
    #[divan::bench]
    fn new_extractor() -> AudioExtractor {
        AudioExtractor::new()
    }
}

mod audio_stage {
    use super::*;

    fn window() -> [f32; 512] {
        CLIP[16_000..16_512].try_into().unwrap()
    }

    #[divan::bench]
    fn fft_power_magnitude(b: Bencher<'_, '_>) {
        let (w, hann) = (window(), internals::hann());
        let mut s = Spectrum::new();
        let (mut p, mut m) = ([0.0; 257], [0.0; 257]);
        b.bench_local(|| s.power_and_magnitude(black_box(&w), &hann, &mut p, &mut m));
    }

    fn power() -> [f32; 257] {
        let mut p = [0.0; 257];
        Spectrum::new().power(&window(), &internals::hann(), &mut p);
        p
    }

    #[divan::bench]
    fn mel_log_energies(b: Bencher<'_, '_>) {
        let (p, bank) = (power(), MelBank::new());
        let mut e = [0.0; 26];
        b.bench_local(|| bank.log_energies(black_box(&p), &mut e));
    }

    #[divan::bench]
    fn mfcc(b: Bencher<'_, '_>) {
        let bank = MelBank::new();
        let mut e = [0.0; 26];
        bank.log_energies(&power(), &mut e);
        let mut c = [0.0; 13];
        b.bench_local(|| bank.mfcc(black_box(&e), &mut c));
    }

    #[divan::bench]
    fn spectral_shape(b: Bencher<'_, '_>) {
        let p = power();
        b.bench(|| {
            let p = black_box(&p);
            (
                internals::centroid(p),
                internals::rolloff(p),
                internals::flatness(p),
            )
        });
    }

    #[divan::bench]
    fn flatness(b: Bencher<'_, '_>) {
        let p = power();
        b.bench(|| internals::flatness(black_box(&p)));
    }

    #[divan::bench]
    fn level_and_zcr(b: Bencher<'_, '_>) {
        let w = window();
        b.bench(|| {
            let w = black_box(&w);
            (internals::level_dbfs(w), internals::zero_crossing_rate(w))
        });
    }

    #[divan::bench]
    fn onsets(b: Bencher<'_, '_>) {
        let mut s = Spectrum::new();
        let (mut p, mut m) = ([0.0; 257], [0.0; 257]);
        s.power_and_magnitude(&window(), &internals::hann(), &mut p, &mut m);
        let mut o = Onsets::new();
        b.bench_local(|| o.push(Some(black_box(&m))));
    }
}

mod visual {
    use super::*;

    /// 128 frames through a reused extractor.
    #[divan::bench]
    fn extract_128_frames(b: Bencher<'_, '_>) {
        let mut v = VisualExtractor::new();
        b.counter(ItemsCount::new(FRAMES.len())).bench_local(|| {
            v.reset();
            v.extend(black_box(&*FRAMES));
            let mut sig = Signature::EMPTY;
            sig.set_visual(&v);
            sig
        });
    }
}

mod visual_stage {
    use super::*;

    fn frame() -> &'static [u8; FRAME_BYTES] {
        &FRAMES[40]
    }

    fn luma() -> Vec<u8> {
        frame()
            .chunks_exact(3)
            .map(|p| internals::ycbcr(p[0], p[1], p[2]).0)
            .collect()
    }

    #[divan::bench]
    fn luma_plane(b: Bencher<'_, '_>) {
        let mut out = [0u8; 2560];
        b.bench_local(|| {
            for (y, p) in out.iter_mut().zip(black_box(frame()).chunks_exact(3)) {
                *y = internals::ycbcr(p[0], p[1], p[2]).0;
            }
        });
    }

    #[divan::bench]
    fn histogram(b: Bencher<'_, '_>) {
        let mut h = [0.0; 52];
        b.bench_local(|| internals::histogram(black_box(frame()), &mut h));
    }

    #[divan::bench]
    fn layout(b: Bencher<'_, '_>) {
        let mut l = [0.0; 48];
        b.bench_local(|| internals::layout(black_box(frame()), &mut l));
    }

    #[divan::bench]
    fn edges(b: Bencher<'_, '_>) {
        let l = luma();
        let mut e = [0.0; 9];
        b.bench_local(|| internals::edges(black_box(&l), &mut e));
    }

    #[divan::bench]
    fn tone(b: Bencher<'_, '_>) {
        let l = luma();
        b.bench(|| internals::tone(black_box(frame()), &l));
    }
}

mod container {
    use super::*;

    /// One hour at 30 fps: 108,000 packets.
    #[divan::bench]
    fn one_hour_of_packets(b: Bencher<'_, '_>) {
        b.counter(ItemsCount::new(108_000usize)).bench(|| {
            let mut c = ContainerStats::new();
            c.geometry(1920, 1080, 30.0, 3600.0);
            for i in 0..108_000u32 {
                let key = i % 60 == 0;
                c.packet(
                    if key { 60_000 } else { 4_000 + i % 997 },
                    key,
                    f64::from(i) / 30.0,
                );
            }
            c.values()
        });
    }
}

mod scoring {
    use super::*;

    /// Statistics and norms over 100,000 rows.
    #[divan::bench(sample_count = 20)]
    fn build_index_100k(b: Bencher<'_, '_>) {
        b.counter(ItemsCount::new(ROWS.len()))
            .bench(|| Index::new(black_box(ROWS.clone()), Default::default()));
    }

    #[divan::bench]
    fn query(b: Bencher<'_, '_>) {
        let index = &*INDEX;
        b.bench(|| index.query(black_box(&ROWS[5])));
    }

    /// A taste profile of 50 files.
    #[divan::bench]
    fn profile_50(b: Bencher<'_, '_>) {
        let index = &*INDEX;
        b.bench(|| {
            index.profile(
                ROWS.iter()
                    .take(50)
                    .zip((0..).map(|i| if i % 5 == 0 { -1.5 } else { 1.0 })),
            )
        });
    }

    /// The top 24 of 100,000 rows.
    #[divan::bench]
    fn rank_100k(b: Bencher<'_, '_>) {
        let index = &*INDEX;
        let q = index.query(&ROWS[5]);
        b.counter(ItemsCount::new(ROWS.len()))
            .bench(|| index.rank::<24>(black_box(&q), |r| r == 5));
    }
}
