//! Colour histogram (HSV, 52 bins), colour layout (YCbCr 4×4) and the
//! per-pixel conversions behind them. All integer maths.

use crate::visual::{FRAME_HEIGHT, FRAME_WIDTH, PIXELS};

/// Bins in the colour histogram: 4 grey + 8 hues × 2 saturations × 3 values.
pub(crate) const HIST_BINS: usize = 52;
/// Cells across and down in the colour layout grid.
pub(crate) const GRID: usize = 4;
/// Values in the colour layout: 16 cells × (Y, Cb, Cr).
pub(crate) const LAYOUT_LEN: usize = GRID * GRID * 3;

const CELL_W: usize = FRAME_WIDTH / GRID;
const CELL_H: usize = FRAME_HEIGHT / GRID;

/// The histogram bin of one pixel.
///
/// Very dark pixels (V < 32) and nearly grey ones (S < 0.15) go into one of 4
/// grey bins by value. Every other pixel goes into one of 8 hue bins of 45°,
/// 2 saturation levels (split at 0.5) and 3 value levels: bin
/// `4 + hue * 6 + sat * 3 + val`.
#[must_use]
#[inline]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "all operands are bounded by 8 * 6 * 255"
)]
pub fn hsv_bin(r: u8, g: u8, b: u8) -> usize {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let c = max - min;
    if max < 32 || c * 100 < 15 * max {
        return usize::from(u8::try_from(max * 4 / 256).unwrap_or(3));
    }
    // Hue times C / 60°, in [0, 6C).
    let h = if max == r {
        let h = g - b;
        if h < 0 { h + 6 * c } else { h }
    } else if max == g {
        b - r + 2 * c
    } else {
        r - g + 4 * c
    };
    let hue = (8 * h / (6 * c)).clamp(0, 7);
    let sat = i32::from(2 * c >= max);
    let val = max * 3 / 256;
    usize::try_from(4 + hue * 6 + sat * 3 + val).unwrap_or(0)
}

/// BT.601 full-range YCbCr (the JPEG conversion) in 16.16 fixed point.
#[must_use]
#[inline]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "bounded: |coefficient| * 255 * 3 < 2^31"
)]
pub fn ycbcr(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    let y = (19595 * r + 38470 * g + 7471 * b + 32768) >> 16;
    let cb = 128 + ((-11059 * r - 21709 * g + 32768 * b + 32768) >> 16);
    let cr = 128 + ((32768 * r - 27439 * g - 5329 * b + 32768) >> 16);
    let clamp = |v: i32| u8::try_from(v.clamp(0, 255)).unwrap_or(u8::MAX);
    (clamp(y), clamp(cb), clamp(cr))
}

/// The fraction of the frame's pixels in each histogram bin.
pub fn histogram(rgb: &[u8], out: &mut [f32; HIST_BINS]) {
    let mut counts = [0u32; HIST_BINS];
    for px in rgb.chunks_exact(3) {
        if let &[r, g, b] = px
            && let Some(n) = counts.get_mut(hsv_bin(r, g, b))
        {
            *n = n.saturating_add(1);
        }
    }
    #[expect(clippy::cast_precision_loss, reason = "2,560 pixels")]
    for (o, &n) in out.iter_mut().zip(&counts) {
        *o = n as f32 / PIXELS as f32;
    }
}

/// The mean Y, Cb and Cr of each 16×10 cell, divided by 255, cell by cell in
/// reading order.
#[expect(
    clippy::arithmetic_side_effects,
    reason = "pixel and cell indices are below 2,560"
)]
pub fn layout(rgb: &[u8], out: &mut [f32; LAYOUT_LEN]) {
    let mut sums = [0u32; LAYOUT_LEN];
    for (i, px) in rgb.chunks_exact(3).enumerate() {
        let (x, y) = (i % FRAME_WIDTH, i / FRAME_WIDTH);
        let cell = (y / CELL_H).min(GRID - 1) * GRID + (x / CELL_W).min(GRID - 1);
        if let &[r, g, b] = px {
            let (yy, cb, cr) = ycbcr(r, g, b);
            if let Some(s) = sums.get_mut(cell * 3..cell * 3 + 3) {
                for (dst, v) in s.iter_mut().zip([yy, cb, cr]) {
                    *dst = dst.saturating_add(u32::from(v));
                }
            }
        }
    }
    #[expect(clippy::cast_precision_loss, reason = "sums below 2^24")]
    for (o, &s) in out.iter_mut().zip(&sums) {
        *o = s as f32 / (CELL_W * CELL_H * 255) as f32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsig;

    #[test]
    fn known_bins() {
        assert_eq!(hsv_bin(0, 0, 0), 0);
        assert_eq!(hsv_bin(255, 255, 255), 3);
        assert_eq!(hsv_bin(128, 128, 128), 2);
        assert_eq!(hsv_bin(255, 0, 0), 9);
        assert_eq!(hsv_bin(0, 255, 0), 21);
        assert_eq!(hsv_bin(0, 0, 255), 39);
        // Dark red is still too dark to have a hue.
        assert_eq!(hsv_bin(31, 0, 0), 0);
        // Pale (S < 0.5) bright red.
        assert_eq!(hsv_bin(255, 160, 160), 6);
        // Magenta sits at 300°, hue bin 6.
        assert_eq!(hsv_bin(255, 0, 255), 4 + 6 * 6 + 3 + 2);
    }

    #[test]
    fn every_colour_has_a_bin() {
        for r in (0..=255).step_by(5) {
            for g in (0..=255).step_by(5) {
                for b in (0..=255).step_by(5) {
                    assert!(hsv_bin(r, g, b) < HIST_BINS);
                }
            }
        }
    }

    #[test]
    fn histogram_sums_to_one() {
        let mut h = [0.0; HIST_BINS];
        histogram(&testsig::solid([255, 0, 0]), &mut h);
        assert_eq!(h[9], 1.0);
        histogram(&testsig::noise_frame(3), &mut h);
        assert!((h.iter().sum::<f32>() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn conversions() {
        assert_eq!(ycbcr(255, 255, 255), (255, 128, 128));
        assert_eq!(ycbcr(0, 0, 0), (0, 128, 128));
        assert_eq!(ycbcr(0, 0, 255), (29, 255, 107));
        assert_eq!(ycbcr(255, 0, 0).2, 255);
    }

    #[test]
    fn layout_halves() {
        let mut l = [0.0; LAYOUT_LEN];
        layout(&testsig::halves([255; 3], [0; 3]), &mut l);
        for cell in 0..16 {
            let want = if cell < 8 { 1.0 } else { 0.0 };
            assert_eq!(l[cell * 3], want, "cell {cell}");
            assert!((l[cell * 3 + 1] - 128.0 / 255.0).abs() < 1e-6);
        }
    }
}
