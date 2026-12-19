//! Spectral shape and loudness of one audio window.
//!
//! Every function here takes one window's power spectrum (257 bins, bin `k`
//! centred on `k * 31.25` Hz) or its 512 raw samples. None of them needs an
//! absolute scale for the power: each is a ratio, a position or a log.

use crate::audio::{BIN_HZ, BINS, NYQUIST};
use crate::lanes;

/// Below this level (dBFS) a window counts as silent.
pub(crate) const SILENCE_DBFS: f32 = -50.0;

/// The lowest level reported (dBFS); digital silence is clamped here.
pub(crate) const FLOOR_DBFS: f32 = -80.0;

/// Added inside logs so that a zero never becomes minus infinity.
pub(crate) const EPSILON: f32 = 1e-10;

/// The frequency of bin `k`.
#[inline]
#[expect(clippy::cast_precision_loss, reason = "k <= 256")]
fn freq(k: usize) -> f32 {
    k as f32 * BIN_HZ
}

/// The centre frequency of every bin.
#[expect(
    clippy::indexing_slicing,
    reason = "const evaluation: a bad index fails the build"
)]
static FREQS: [f32; BINS] = {
    let mut f = [0.0; BINS];
    let mut k = 0;
    while k < BINS {
        f[k] = freq_const(k);
        k += 1;
    }
    f
};

#[expect(clippy::cast_precision_loss, reason = "k <= 256")]
const fn freq_const(k: usize) -> f32 {
    k as f32 * BIN_HZ
}

/// The spectrum's centre of mass in Hz (how bright the sound is), or 0 for an
/// all-zero spectrum.
#[must_use]
pub fn centroid(power: &[f32]) -> f32 {
    let total = lanes::sum(power);
    if total <= 0.0 {
        return 0.0;
    }
    let weighted = lanes::dot(&FREQS, power);
    weighted / total
}

/// The frequency in Hz below which 85% of the energy lies, or 0 for an
/// all-zero spectrum.
#[must_use]
pub fn rolloff(power: &[f32]) -> f32 {
    let total = lanes::sum(power);
    if total <= 0.0 {
        return 0.0;
    }
    let target = 0.85 * total;
    let mut seen = 0.0;
    for (k, &p) in power.iter().enumerate() {
        seen += p;
        if seen >= target {
            return freq(k);
        }
    }
    NYQUIST
}

/// The geometric mean of the power over its arithmetic mean: 1 for a
/// perfectly flat spectrum, about 0.56 for one window of white noise, and
/// near 0 for a pure tone. An all-zero spectrum counts as flat.
#[must_use]
pub fn flatness(power: &[f32]) -> f32 {
    if power.is_empty() {
        return 0.0;
    }
    #[expect(clippy::cast_precision_loss, reason = "a spectrum has 257 bins")]
    let count = power.len() as f32;
    let total = lanes::sum(power);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a mean log of f32 values fits f32"
    )]
    let mean_log = (sum_ln(power) / f64::from(count)) as f32;
    let arithmetic = total / count + EPSILON;
    (mean_log.exp() / arithmetic).clamp(0.0, 1.0)
}

/// `Σ ln(p + ε)` without a logarithm per value.
///
/// Each `p + ε` is split into its binary exponent and a mantissa in `[1, 2)`
/// straight from its bits. The exponents add up as integers, and the
/// mantissas multiply in `f64`, which cannot overflow for up to 1,023 of
/// them, so one logarithm at the end gives the sum. Four running products
/// keep the multiplies independent of each other.
fn sum_ln(power: &[f32]) -> f64 {
    const MANTISSA: u32 = 0x007F_FFFF;
    const ONE: u32 = 0x3F80_0000;
    let mut exps = 0i64;
    let mut logs = 0.0f64;
    let mut split = |p: f32| -> f64 {
        // p + ε is positive and normal for any p >= 0; anything else
        // (negative or NaN) is treated as 0.
        let x = if p >= 0.0 { p + EPSILON } else { EPSILON };
        let x = if x.is_finite() { x } else { f32::MAX };
        let bits = x.to_bits();
        exps = exps.saturating_add(i64::from(bits >> 23).wrapping_sub(127));
        f64::from(f32::from_bits((bits & MANTISSA) | ONE))
    };
    // Each running product takes at most 1,023 mantissas below 2.
    for chunk in power.chunks(1023 * 4) {
        let mut prods = [1.0f64; 4];
        let mut quads = chunk.chunks_exact(4);
        for q in &mut quads {
            if let &[a, b, c, d] = q {
                for (prod, m) in prods
                    .iter_mut()
                    .zip([split(a), split(b), split(c), split(d)])
                {
                    *prod *= m;
                }
            }
        }
        for (prod, &p) in prods.iter_mut().zip(quads.remainder()) {
            *prod *= split(p);
        }
        logs += prods.iter().map(|p| p.ln()).sum::<f64>();
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "the exponent sum is far below 2^52"
    )]
    let from_exps = exps as f64 * std::f64::consts::LN_2;
    logs + from_exps
}

/// The fraction of neighbouring sample pairs whose signs differ.
#[must_use]
pub fn zero_crossing_rate(samples: &[f32]) -> f32 {
    let pairs = samples.len().saturating_sub(1);
    if pairs == 0 {
        return 0.0;
    }
    let crossings = samples
        .windows(2)
        .filter(|w| matches!(w, [a, b] if a * b < 0.0))
        .count();
    #[expect(clippy::cast_precision_loss, reason = "a window has 512 samples")]
    let rate = crossings as f32 / pairs as f32;
    rate
}

/// The RMS level in dBFS, clamped to `[-80, 0]`. A full-scale sine is about
/// -3.01 dBFS.
#[must_use]
pub fn level_dbfs(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return FLOOR_DBFS;
    }
    let sum_sq = lanes::sum_sq(samples);
    #[expect(clippy::cast_precision_loss, reason = "a window has 512 samples")]
    let rms = (sum_sq / samples.len() as f32).sqrt();
    let db = 20.0 * (rms + EPSILON).log10();
    // NaN input must not become a level.
    if db.is_nan() {
        FLOOR_DBFS
    } else {
        db.clamp(FLOOR_DBFS, 0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{Spectrum, hann};
    use crate::testsig;

    fn power_of(samples: &[f32; 512]) -> [f32; 257] {
        let mut out = [0.0; 257];
        Spectrum::new().power(samples, &hann(), &mut out);
        out
    }

    #[test]
    fn sine_shape() {
        let sine = testsig::sine_window(1000.0, 1.0);
        let p = power_of(&sine);
        assert!((centroid(&p) - 1000.0).abs() < 40.0, "{}", centroid(&p));
        let r = rolloff(&p);
        assert!((1000.0..=1100.0).contains(&r), "{r}");
        assert!(flatness(&p) < 0.05, "{}", flatness(&p));
        assert!((zero_crossing_rate(&sine) - 0.125).abs() < 0.005);
        assert!(
            (level_dbfs(&sine) + 3.0103).abs() < 0.01,
            "{}",
            level_dbfs(&sine)
        );
    }

    #[test]
    fn flat_spectrum_is_flat() {
        assert!((flatness(&[3.0; 257]) - 1.0).abs() < 1e-5);
        assert_eq!(flatness(&[]), 0.0);
        assert!(flatness(&[0.0; 257]) >= 0.0);
    }

    #[test]
    fn white_noise_flatness() {
        let mut rng = testsig::Rng::new(7);
        let mut total = 0.0;
        for _ in 0..20 {
            let mut w = [0.0f32; 512];
            for s in &mut w {
                *s = rng.next_f32_signed();
            }
            let f = flatness(&power_of(&w));
            assert!((0.4..=0.75).contains(&f), "{f}");
            total += f;
        }
        assert!((total / 20.0 - 0.56).abs() < 0.05, "{}", total / 20.0);
    }

    proptest::proptest! {
        #[test]
        fn sum_ln_is_exact(power in proptest::collection::vec(0f32..1e6, 0..400)) {
            let want: f64 = power.iter().map(|&p| f64::from(p + EPSILON).ln()).sum();
            let got = sum_ln(&power);
            proptest::prop_assert!((want - got).abs() < 1e-6 * (1.0 + want.abs()), "{want} vs {got}");
        }
    }

    #[test]
    fn sum_ln_odd_inputs() {
        let tiny = f64::from(EPSILON).ln();
        assert!((sum_ln(&[-1.0, f32::NAN]) - 2.0 * tiny).abs() < 1e-9);
        assert!(sum_ln(&[f32::INFINITY]).is_finite());
        assert_eq!(sum_ln(&[]), 0.0);
        // More values than one batch of products can hold.
        let many = vec![1.9f32; 10_000];
        assert!((sum_ln(&many) - 10_000.0 * f64::from(1.9f32 + EPSILON).ln()).abs() < 1e-6);
    }

    #[test]
    fn zcr_extremes() {
        let alt: Vec<f32> = (0..512)
            .map(|i| if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        assert_eq!(zero_crossing_rate(&alt), 1.0);
        assert_eq!(zero_crossing_rate(&[0.5; 512]), 0.0);
        assert_eq!(zero_crossing_rate(&[1.0]), 0.0);
    }

    #[test]
    fn silence_and_bad_input() {
        assert_eq!(level_dbfs(&[0.0; 512]), FLOOR_DBFS);
        assert_eq!(level_dbfs(&[f32::NAN; 512]), FLOOR_DBFS);
        assert_eq!(level_dbfs(&[]), FLOOR_DBFS);
        assert_eq!(level_dbfs(&[4.0; 512]), 0.0);
        assert_eq!(centroid(&[0.0; 257]), 0.0);
        assert_eq!(rolloff(&[0.0; 257]), 0.0);
    }

    #[test]
    fn dc_rolloff_is_low() {
        let mut p = [0.0; 257];
        p[0] = 1.0;
        assert_eq!(rolloff(&p), 0.0);
        assert_eq!(centroid(&p), 0.0);
        let mut top = [0.0; 257];
        top[256] = 1.0;
        assert_eq!(rolloff(&top), 8000.0);
    }
}
