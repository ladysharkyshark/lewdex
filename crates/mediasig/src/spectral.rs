//! Spectral shape and loudness of one audio window.
//!
//! Every function here takes one window's power spectrum (257 bins, bin `k`
//! centred on `k * 31.25` Hz) or its 512 raw samples. None of them needs an
//! absolute scale for the power: each is a ratio, a position or a log.

use crate::audio::{BIN_HZ, NYQUIST};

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

/// The spectrum's centre of mass in Hz (how bright the sound is), or 0 for an
/// all-zero spectrum.
#[must_use]
pub fn centroid(power: &[f32]) -> f32 {
    let total: f32 = power.iter().sum();
    if total <= 0.0 {
        return 0.0;
    }
    let weighted: f32 = power.iter().enumerate().map(|(k, p)| freq(k) * p).sum();
    weighted / total
}

/// The frequency in Hz below which 85% of the energy lies, or 0 for an
/// all-zero spectrum.
#[must_use]
pub fn rolloff(power: &[f32]) -> f32 {
    let total: f32 = power.iter().sum();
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
    let total: f32 = power.iter().sum();
    let log_sum: f32 = power.iter().map(|&p| (p + EPSILON).ln()).sum();
    let geometric = (log_sum / count).exp();
    let arithmetic = total / count + EPSILON;
    (geometric / arithmetic).clamp(0.0, 1.0)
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
    let sum_sq: f32 = samples.iter().map(|x| x * x).sum();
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
