//! Mel filter bank and MFCCs.

use std::f32::consts::PI;

use crate::audio::{BIN_HZ, BINS, NYQUIST};

/// Number of mel bands.
pub(crate) const BANDS: usize = 26;
/// Number of cepstral coefficients kept (c1 to c13; c0 is skipped).
pub(crate) const MFCCS: usize = 13;

/// Hz to mel (the HTK formula).
#[must_use]
pub fn mel(f: f32) -> f32 {
    2595.0 * (1.0 + f / 700.0).log10()
}

/// Mel to Hz.
#[must_use]
pub fn hz(m: f32) -> f32 {
    700.0 * (10f32.powf(m / 2595.0) - 1.0)
}

/// The 28 band edges, evenly spaced in mel from 0 Hz to 8,000 Hz.
fn points() -> [f32; BANDS + 2] {
    let top = mel(NYQUIST);
    #[expect(clippy::cast_precision_loss, reason = "i < 28")]
    std::array::from_fn(|i| hz(top * i as f32 / (BANDS + 1) as f32))
}

/// Height at `f` of the triangle rising from `lo` to `peak` and falling to
/// `hi`.
fn triangle(lo: f32, peak: f32, hi: f32, f: f32) -> f32 {
    if f <= lo || f >= hi {
        0.0
    } else if f <= peak {
        (f - lo) / (peak - lo)
    } else {
        (hi - f) / (hi - peak)
    }
}

/// Room for the widest triangle (the top band touches 47 bins).
const MAX_WIDTH: usize = 64;

/// The 26 triangular mel filters and the DCT-II table, built once.
///
/// Each triangle covers only a few bins, so a band is stored as its first
/// bin and a fixed-size run of weights: about 500 multiply-adds per window
/// instead of 26 × 257.
#[derive(Debug, Clone)]
pub struct MelBank {
    /// `(first bin, number of bins)` per band.
    spans: [(usize, usize); BANDS],
    /// Band `b`'s weights for bins `spans[b].0 ..`, zero-padded.
    weights: [[f32; MAX_WIDTH]; BANDS],
    /// `cos[i][b] = cos(pi * (i + 1) * (b + 0.5) / 26)`.
    cos: [[f32; BANDS]; MFCCS],
}

impl Default for MelBank {
    fn default() -> Self {
        Self::new()
    }
}

impl MelBank {
    /// Builds the filters and the cosine table.
    #[must_use]
    pub fn new() -> Self {
        let p = points();
        let mut spans = [(0, 0); BANDS];
        let mut weights = [[0.0; MAX_WIDTH]; BANDS];
        for ((span, row), edges) in spans.iter_mut().zip(&mut weights).zip(p.windows(3)) {
            let &[lo, peak, hi] = edges else { continue };
            #[expect(clippy::cast_precision_loss, reason = "k <= 256")]
            let mut bins = (0..BINS).filter(|&k| triangle(lo, peak, hi, k as f32 * BIN_HZ) > 0.0);
            let Some(first) = bins.next() else { continue };
            let last = bins.next_back().unwrap_or(first);
            let len = last.saturating_sub(first).saturating_add(1).min(MAX_WIDTH);
            *span = (first, len);
            for (k, w) in (first..).zip(row.iter_mut().take(len)) {
                #[expect(clippy::cast_precision_loss, reason = "k <= 256")]
                let f = k as f32 * BIN_HZ;
                *w = triangle(lo, peak, hi, f);
            }
        }
        #[expect(
            clippy::cast_precision_loss,
            clippy::arithmetic_side_effects,
            reason = "small indices"
        )]
        let cos = std::array::from_fn(|i| {
            std::array::from_fn(|b| (PI * (i + 1) as f32 * (b as f32 + 0.5) / BANDS as f32).cos())
        });
        Self {
            spans,
            weights,
            cos,
        }
    }

    /// The natural log of each band's energy.
    pub fn log_energies(&self, power: &[f32; BINS], out: &mut [f32; BANDS]) {
        for ((o, &(first, len)), row) in out.iter_mut().zip(&self.spans).zip(&self.weights) {
            let bins = power.get(first..).unwrap_or_default();
            let e: f32 = row.iter().take(len).zip(bins).map(|(w, p)| w * p).sum();
            *o = (e + crate::spectral::EPSILON).ln();
        }
    }

    /// c1 to c13 of the DCT-II of the log band energies.
    pub fn mfcc(&self, log_energy: &[f32; BANDS], out: &mut [f32; MFCCS]) {
        for (o, row) in out.iter_mut().zip(&self.cos) {
            *o = row.iter().zip(log_energy).map(|(c, e)| c * e).sum();
        }
    }

    /// Band `b`'s weight at bin `k`.
    #[cfg(test)]
    fn weight(&self, b: usize, k: usize) -> f32 {
        let (first, len) = self.spans[b];
        if k >= first && k < first + len {
            self.weights[b][k - first]
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale() {
        assert!((mel(700.0) - 781.17).abs() < 0.01);
        assert_eq!(mel(0.0), 0.0);
        for f in [0.0, 31.25, 440.0, 1000.0, 4000.0, 8000.0] {
            assert!((hz(mel(f)) - f).abs() < 0.05 + f * 1e-5, "{f}");
        }
    }

    #[test]
    fn band_edges() {
        let p = points();
        assert_eq!(p[0], 0.0);
        assert!((p[BANDS + 1] - 8000.0).abs() < 0.5);
        assert!(p.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn filters_cover_the_spectrum_once() {
        let bank = MelBank::new();
        // Between the first and last peaks, neighbouring triangles add to 1.
        let p = points();
        for k in 0..BINS {
            let f = k as f32 * BIN_HZ;
            let sum: f32 = (0..BANDS).map(|b| bank.weight(b, k)).sum();
            if f > p[1] && f < p[BANDS] {
                assert!((sum - 1.0).abs() < 1e-4, "bin {k}: {sum}");
            }
            assert!(sum <= 1.0 + 1e-4);
        }
        // Every band touches at least one bin, and no band was cut short.
        for (b, &(_, len)) in bank.spans.iter().enumerate() {
            assert!(len > 0 && len < MAX_WIDTH, "band {b}: {len}");
        }
        let non_zero: usize = bank.spans.iter().map(|s| s.1).sum();
        assert!(non_zero < 600, "{non_zero}");
    }

    /// The plain dense version: every band against every bin.
    fn dense_log_energies(power: &[f32; BINS]) -> [f32; BANDS] {
        let p = points();
        std::array::from_fn(|b| {
            let e: f32 = (0..BINS)
                .map(|k| triangle(p[b], p[b + 1], p[b + 2], k as f32 * BIN_HZ) * power[k])
                .sum();
            (e + 1e-10).ln()
        })
    }

    proptest::proptest! {
        #[test]
        fn sparse_equals_dense(power in proptest::collection::vec(0f32..1e4, BINS)) {
            let power: [f32; BINS] = power.try_into().unwrap();
            let mut fast = [0.0; BANDS];
            MelBank::new().log_energies(&power, &mut fast);
            for (a, b) in fast.iter().zip(dense_log_energies(&power)) {
                proptest::prop_assert!((a - b).abs() < 1e-4, "{a} vs {b}");
            }
        }
    }

    #[test]
    fn zero_power() {
        let bank = MelBank::new();
        let mut e = [1.0; BANDS];
        bank.log_energies(&[0.0; BINS], &mut e);
        assert!(e.iter().all(|&x| (x - 1e-10f32.ln()).abs() < 1e-3));
    }

    #[test]
    fn flat_log_energies_have_no_shape() {
        let bank = MelBank::new();
        let mut c = [1.0; MFCCS];
        bank.mfcc(&[3.5; BANDS], &mut c);
        assert!(c.iter().all(|x| x.abs() < 1e-4), "{c:?}");
    }

    #[test]
    fn one_cosine_gives_one_coefficient() {
        let bank = MelBank::new();
        let e: [f32; BANDS] = std::array::from_fn(|b| (PI * (b as f32 + 0.5) / BANDS as f32).cos());
        let mut c = [0.0; MFCCS];
        bank.mfcc(&e, &mut c);
        assert!((c[0] - 13.0).abs() < 1e-3, "{c:?}");
        assert!(c[1..].iter().all(|x| x.abs() < 1e-4), "{c:?}");
    }
}
