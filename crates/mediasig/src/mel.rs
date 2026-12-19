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

/// The 26 triangular mel filters and the DCT-II table, built once.
#[derive(Debug, Clone)]
pub struct MelBank {
    /// `weights[b][k]`: height of band `b`'s triangle at bin `k`.
    weights: Box<[[f32; BINS]; BANDS]>,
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
        let mut weights = Box::new([[0.0; BINS]; BANDS]);
        for (row, edges) in weights.iter_mut().zip(p.windows(3)) {
            if let &[lo, peak, hi] = edges {
                for (k, w) in row.iter_mut().enumerate() {
                    #[expect(clippy::cast_precision_loss, reason = "k <= 256")]
                    let f = k as f32 * BIN_HZ;
                    *w = triangle(lo, peak, hi, f);
                }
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
        Self { weights, cos }
    }

    /// The natural log of each band's energy.
    pub fn log_energies(&self, power: &[f32; BINS], out: &mut [f32; BANDS]) {
        for (o, row) in out.iter_mut().zip(self.weights.iter()) {
            let e: f32 = row.iter().zip(power).map(|(w, p)| w * p).sum();
            *o = (e + crate::spectral::EPSILON).ln();
        }
    }

    /// c1 to c13 of the DCT-II of the log band energies.
    pub fn mfcc(&self, log_energy: &[f32; BANDS], out: &mut [f32; MFCCS]) {
        for (o, row) in out.iter_mut().zip(&self.cos) {
            *o = row.iter().zip(log_energy).map(|(c, e)| c * e).sum();
        }
    }

    /// The number of non-zero filter weights.
    #[cfg(test)]
    fn non_zero(&self) -> usize {
        self.weights.iter().flatten().filter(|w| **w != 0.0).count()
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
            let sum: f32 = bank.weights.iter().map(|row| row[k]).sum();
            if f > p[1] && f < p[BANDS] {
                assert!((sum - 1.0).abs() < 1e-4, "bin {k}: {sum}");
            }
            assert!(sum <= 1.0 + 1e-4);
        }
        assert!(bank.non_zero() < 600, "{}", bank.non_zero());
        // Every band touches at least one bin.
        assert!(bank.weights.iter().all(|row| row.iter().any(|w| *w > 0.0)));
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
