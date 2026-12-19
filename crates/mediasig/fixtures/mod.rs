//! Deterministic test media shared by the unit tests, the integration tests
//! and the benchmarks.
//!
//! Everything is generated from fixed seeds, so every run (and every machine)
//! sees exactly the same samples and pixels. Nothing here is part of the
//! crate's API: it is compiled into each test or bench target with `#[path]`.
#![allow(dead_code, reason = "each target uses a different subset")]
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test media generators favour clarity over checked maths"
)]

use std::f32::consts::{PI, TAU};

/// Audio sample rate of every clip.
pub const RATE: usize = 16_000;
/// Frame width of every video frame.
pub const W: usize = 64;
/// Frame height of every video frame.
pub const H: usize = 40;
/// Bytes in one RGB frame.
pub const FRAME: usize = W * H * 3;

/// xorshift64* — small, fast and good enough for test noise.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in `[0, 1)`.
    pub fn next_f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }

    /// Uniform in `[-1, 1)`.
    pub fn next_f32_signed(&mut self) -> f32 {
        self.next_f32() * 2.0 - 1.0
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

// ---------------------------------------------------------------- audio --

/// One 512-sample window of a sine.
pub fn sine_window(freq: f32, amp: f32) -> [f32; 512] {
    std::array::from_fn(|n| amp * (TAU * freq * n as f32 / RATE as f32).sin())
}

pub fn silence(seconds: f32) -> Vec<f32> {
    vec![0.0; (seconds * RATE as f32) as usize]
}

pub fn tone(seconds: f32, freq: f32, amp: f32) -> Vec<f32> {
    (0..(seconds * RATE as f32) as usize)
        .map(|n| amp * (TAU * freq * n as f32 / RATE as f32).sin())
        .collect()
}

pub fn white_noise(seconds: f32, amp: f32, seed: u64) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    (0..(seconds * RATE as f32) as usize)
        .map(|_| amp * rng.next_f32_signed())
        .collect()
}

/// One full-scale sample every `period` seconds, starting half a period in.
pub fn clicks(seconds: f32, period: f32) -> Vec<f32> {
    let mut out = silence(seconds);
    let step = (period * RATE as f32) as usize;
    let mut at = step / 2;
    while at < out.len() {
        out[at] = 1.0;
        at += step;
    }
    out
}

/// Noise bursts shaped like syllables (about 4 a second) through two
/// resonances that wander like formants, with short pauses between phrases.
pub fn speechlike(seconds: f32, seed: u64) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    let n = (seconds * RATE as f32) as usize;
    let mut out = Vec::with_capacity(n);
    let (mut y1, mut y2, mut z1, mut z2) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    let mut f1 = 500.0f32;
    let mut f2 = 1500.0f32;
    for i in 0..n {
        let t = i as f32 / RATE as f32;
        if i % 4000 == 0 {
            f1 = 300.0 + 600.0 * rng.next_f32();
            f2 = 900.0 + 1800.0 * rng.next_f32();
        }
        let syllable = (PI * 4.0 * t).sin().max(0.0).powi(2);
        let phrase = if (t % 3.0) < 2.4 { 1.0 } else { 0.0 };
        // Voiced buzz at about 140 Hz plus a little breath noise.
        let buzz = if (t * 140.0).fract() < 0.1 {
            1.0
        } else {
            -0.11
        };
        let x = (buzz + 0.3 * rng.next_f32_signed()) * syllable * phrase;
        let (r, c1) = (0.97f32, (TAU * f1 / RATE as f32).cos());
        let y = x + 2.0 * r * c1 * y1 - r * r * y2;
        y2 = y1;
        y1 = y;
        let c2 = (TAU * f2 / RATE as f32).cos();
        let z = x + 2.0 * r * c2 * z1 - r * r * z2;
        z2 = z1;
        z1 = z;
        out.push(0.02 * (y + 0.5 * z));
    }
    normalise(&mut out, 0.5);
    out
}

/// A chord pad with a kick drum every half second and hi-hat ticks.
pub fn musiclike(seconds: f32, seed: u64) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    let n = (seconds * RATE as f32) as usize;
    let chord = [220.0f32, 277.18, 329.63, 440.0];
    (0..n)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            let pad: f32 = chord.iter().map(|f| (TAU * f * t).sin()).sum::<f32>() * 0.08;
            let beat = t % 0.5;
            let kick = (TAU * (60.0 + 90.0 * (-beat * 30.0).exp()) * beat).sin()
                * (-beat * 12.0).exp()
                * 0.5;
            let tick = (t + 0.25) % 0.5;
            let hat = rng.next_f32_signed() * (-tick * 200.0).exp() * 0.15;
            pad + kick + hat
        })
        .collect()
}

fn normalise(xs: &mut [f32], peak: f32) {
    let max = xs.iter().fold(0.0f32, |m, x| m.max(x.abs()));
    if max > 0.0 {
        for x in xs {
            *x *= peak / max;
        }
    }
}

/// The standard audio clips, each `seconds` long.
pub fn audio_corpus(seconds: f32) -> Vec<(&'static str, Vec<f32>)> {
    vec![
        ("tone", tone(seconds, 440.0, 0.5)),
        ("noise", white_noise(seconds, 0.3, 1)),
        ("clicks", clicks(seconds, 0.5)),
        ("speech", speechlike(seconds, 2)),
        ("music", musiclike(seconds, 3)),
        ("silence", silence(seconds)),
    ]
}

/// A mixed clip that cycles through speech, music, noise and quiet parts:
/// the input for throughput benchmarks.
pub fn mixed_clip(seconds: f32) -> Vec<f32> {
    let part = 5.0;
    let mut out = Vec::new();
    let mut i = 0u64;
    while (out.len() as f32) < seconds * RATE as f32 {
        let piece = match i % 4 {
            0 => speechlike(part, i),
            1 => musiclike(part, i),
            2 => white_noise(part, 0.1, i),
            _ => {
                let mut q = white_noise(part, 0.001, i);
                q.extend(tone(1.0, 330.0, 0.4));
                q
            }
        };
        out.extend(piece);
        i += 1;
    }
    out.truncate((seconds * RATE as f32) as usize);
    out
}

/// Samples as little-endian f32 bytes, as ffmpeg's `-f f32le` writes them.
pub fn f32le(samples: &[f32]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

// --------------------------------------------------------------- frames --

pub type Frame = Vec<u8>;

pub fn frame_from(mut px: impl FnMut(usize, usize) -> [u8; 3]) -> Frame {
    let mut out = Vec::with_capacity(FRAME);
    for y in 0..H {
        for x in 0..W {
            out.extend(px(x, y));
        }
    }
    out
}

pub fn solid(rgb: [u8; 3]) -> Frame {
    frame_from(|_, _| rgb)
}

/// `top` above `bottom`, split at half height.
pub fn halves(top: [u8; 3], bottom: [u8; 3]) -> Frame {
    frame_from(|_, y| if y < H / 2 { top } else { bottom })
}

/// Black and white stripes `width` pixels wide; vertical stripes change from
/// left to right.
pub fn stripes(vertical: bool, width: usize) -> Frame {
    frame_from(|x, y| {
        let i = if vertical { x } else { y };
        if (i / width).is_multiple_of(2) {
            [0; 3]
        } else {
            [255; 3]
        }
    })
}

pub fn noise_frame(seed: u64) -> Frame {
    let mut rng = Rng::new(seed);
    frame_from(|_, _| {
        [
            rng.next_u64() as u8,
            rng.next_u64() as u8,
            rng.next_u64() as u8,
        ]
    })
}

/// Frame `t` of a scene: a coloured gradient sky, a horizon, and soft blobs
/// that drift; `seed` picks the palette and the blobs.
pub fn scene(t: usize, seed: u64) -> Frame {
    let mut rng = Rng::new(seed);
    let sky = [
        rng.below(256) as f32,
        rng.below(256) as f32,
        rng.below(256) as f32,
    ];
    let ground = [
        rng.below(256) as f32,
        rng.below(256) as f32,
        rng.below(256) as f32,
    ];
    let blobs: Vec<(f32, f32, f32, f32, [f32; 3])> = (0..4)
        .map(|_| {
            (
                rng.next_f32() * W as f32,
                rng.next_f32() * H as f32,
                rng.next_f32_signed() * 1.5,
                4.0 + 8.0 * rng.next_f32(),
                [
                    rng.below(256) as f32,
                    rng.below(256) as f32,
                    rng.below(256) as f32,
                ],
            )
        })
        .collect();
    let tf = t as f32;
    frame_from(|x, y| {
        let (xf, yf) = (x as f32, y as f32);
        let base = if y < H * 3 / 5 { sky } else { ground };
        let shade = 0.6 + 0.4 * yf / H as f32;
        let mut c = base.map(|v| v * shade);
        for &(bx, by, vx, r, col) in &blobs {
            let cx = (bx + vx * tf).rem_euclid(W as f32);
            let d2 = (xf - cx).powi(2) + (yf - by).powi(2);
            let a = (-d2 / (r * r)).exp();
            for (ch, b) in c.iter_mut().zip(col) {
                *ch = *ch * (1.0 - a) + b * a;
            }
        }
        c.map(|v| v.clamp(0.0, 255.0) as u8)
    })
}

/// `n` frames of the scene for `seed`.
pub fn video(n: usize, seed: u64) -> Vec<Frame> {
    (0..n).map(|t| scene(t * 3, seed)).collect()
}
