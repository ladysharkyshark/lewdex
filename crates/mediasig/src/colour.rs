//! The per-pixel pass: Y plane, colour histogram (HSV, 52 bins), colour
//! layout (YCbCr 4×4) and the sums behind brightness, contrast and
//! saturation. Integer maths throughout, apart from one multiply per pixel
//! for saturation.

use crate::visual::{FRAME_BYTES, FRAME_HEIGHT, FRAME_WIDTH, PIXELS};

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
/// `4 + hue * 6 + sat * 3 + val`. No division: the hue bin is found by
/// comparing against the 7 bin edges.
#[must_use]
#[inline]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "all operands are below 8 * 6 * 255"
)]
pub fn hsv_bin(r: u8, g: u8, b: u8) -> usize {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let c = max - min;
    if max < 32 || c * 100 < 15 * max {
        // max / 64 is 0 to 3.
        return usize::try_from(max >> 6).unwrap_or(0);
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
    let hue = hue_bin(h, c);
    let sat = i32::from(2 * c >= max);
    let val = (max * 3) >> 8;
    usize::try_from(4 + hue * 6 + sat * 3 + val).unwrap_or(0)
}

/// `ceil(2^23 / 3c)` for every chroma `c` (0 for 0).
#[expect(clippy::indexing_slicing, reason = "const evaluation over 1..256")]
static HUE_MULTIPLIER: [u32; 256] = {
    let mut t = [0; 256];
    let mut c = 1;
    while c < 256 {
        t[c] = (1u32 << 23).div_ceil(3 * c as u32);
        c += 1;
    }
    t
};

/// `floor(8h / 6c) = floor(4h / 3c)` for `0 <= h < 6c`, by one multiply and a
/// shift instead of a division.
///
/// Multiplying by `ceil(2^k / d)` and shifting right by `k` divides exactly by
/// `d` whenever the numerator is below `2^n` and `k >= n + log2(d)`
/// (Granlund and Montgomery, 1994). Here the numerator `4h` is below
/// `6,120 < 2^13` and `d = 3c` is below `2^10`, so `k = 23` suffices. A test
/// checks every `(h, c)` pair against a real division.
#[inline]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "4h < 2^13 and the multiplier < 2^22"
)]
fn hue_bin(h: i32, c: i32) -> i32 {
    let m = HUE_MULTIPLIER
        .get(usize::try_from(c).unwrap_or(0))
        .copied()
        .unwrap_or(0);
    let x = u64::try_from(4 * h).unwrap_or(0);
    i32::try_from((x * u64::from(m)) >> 23).unwrap_or(7).min(7)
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

/// `1 / v` for every byte value (`0` for 0), so saturation needs a multiply
/// rather than a division per pixel.
#[expect(
    clippy::indexing_slicing,
    clippy::cast_precision_loss,
    reason = "const evaluation over 0..256"
)]
static RECIPROCAL: [f32; 256] = {
    let mut t = [0.0; 256];
    let mut v = 1;
    while v < 256 {
        t[v] = 1.0 / v as f32;
        v += 1;
    }
    t
};

/// What one pass over a frame's pixels collects.
#[derive(Debug, Clone, PartialEq)]
pub struct Scan {
    /// Pixels per histogram bin.
    pub counts: [u32; HIST_BINS],
    /// Sums of Y, Cb and Cr per layout cell, cell by cell in reading order.
    pub cells: [u32; LAYOUT_LEN],
    /// Σ Y.
    pub sum_y: u64,
    /// Σ Y².
    pub sum_y2: u64,
    /// Σ (max - min) / max.
    pub sum_sat: f32,
}

/// One pass over a frame: fills `luma` with its Y plane and collects the
/// histogram, layout and tone sums.
///
/// The frame is walked row by row and, within a row, one 16-pixel layout cell
/// at a time, so every pixel's cell is known without any division.
#[must_use]
pub fn scan(frame: &[u8; FRAME_BYTES], luma: &mut [u8; PIXELS]) -> Scan {
    let mut out = Scan {
        counts: [0; HIST_BINS],
        cells: [0; LAYOUT_LEN],
        sum_y: 0,
        sum_y2: 0,
        sum_sat: 0.0,
    };
    let rows = frame
        .chunks_exact(FRAME_WIDTH * 3)
        .zip(luma.chunks_exact_mut(FRAME_WIDTH));
    for (row, (rgb_row, luma_row)) in rows.enumerate() {
        let cell_row = (row / CELL_H).min(GRID - 1);
        let cells = out
            .cells
            .chunks_exact_mut(GRID * 3)
            .nth(cell_row)
            .unwrap_or_default();
        let parts = rgb_row
            .chunks_exact(CELL_W * 3)
            .zip(luma_row.chunks_exact_mut(CELL_W));
        for ((rgb, lum), cell) in parts.zip(cells.chunks_exact_mut(3)) {
            let (mut sy, mut scb, mut scr, mut sy2) = (0u32, 0u32, 0u32, 0u32);
            let mut sat = 0.0f32;
            for (px, l) in rgb.chunks_exact(3).zip(lum.iter_mut()) {
                let &[r, g, b] = px else { continue };
                let (y, cb, cr) = ycbcr(r, g, b);
                *l = y;
                let y = u32::from(y);
                sy = sy.saturating_add(y);
                sy2 = sy2.saturating_add(y.saturating_mul(y));
                scb = scb.saturating_add(u32::from(cb));
                scr = scr.saturating_add(u32::from(cr));
                let max = r.max(g).max(b);
                let min = r.min(g).min(b);
                sat += f32::from(max.abs_diff(min))
                    * RECIPROCAL.get(usize::from(max)).copied().unwrap_or(0.0);
                if let Some(n) = out.counts.get_mut(hsv_bin(r, g, b)) {
                    *n = n.saturating_add(1);
                }
            }
            for (dst, v) in cell.iter_mut().zip([sy, scb, scr]) {
                *dst = dst.saturating_add(v);
            }
            out.sum_y = out.sum_y.saturating_add(u64::from(sy));
            out.sum_y2 = out.sum_y2.saturating_add(u64::from(sy2));
            out.sum_sat += sat;
        }
    }
    out
}

impl Scan {
    /// The fraction of the frame's pixels in each histogram bin.
    pub fn histogram(&self, out: &mut [f32; HIST_BINS]) {
        #[expect(clippy::cast_precision_loss, reason = "2,560 pixels")]
        for (o, &n) in out.iter_mut().zip(&self.counts) {
            *o = n as f32 / PIXELS as f32;
        }
    }

    /// The mean Y, Cb and Cr of each 16×10 cell, divided by 255.
    pub fn layout(&self, out: &mut [f32; LAYOUT_LEN]) {
        #[expect(clippy::cast_precision_loss, reason = "sums below 2^24")]
        for (o, &s) in out.iter_mut().zip(&self.cells) {
            *o = s as f32 / (CELL_W * CELL_H * 255) as f32;
        }
    }

    /// Brightness (mean Y / 255), RMS contrast (spread of Y / 128) and mean
    /// saturation.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "exact integers below 2^53, results in [0, 1]"
    )]
    pub fn tone(&self) -> [f32; 3] {
        let n = PIXELS as f64;
        let mean = self.sum_y as f64 / n;
        let var = (self.sum_y2 as f64 / n - mean * mean).max(0.0);
        [
            (mean / 255.0) as f32,
            (var.sqrt() / 128.0) as f32,
            self.sum_sat / PIXELS as f32,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsig;

    /// The bin as first written, with divisions.
    fn hsv_bin_reference(r: u8, g: u8, b: u8) -> usize {
        let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let c = max - min;
        if max < 32 || c * 100 < 15 * max {
            return (max * 4 / 256) as usize;
        }
        let h = if max == r {
            let h = g - b;
            if h < 0 { h + 6 * c } else { h }
        } else if max == g {
            b - r + 2 * c
        } else {
            r - g + 4 * c
        };
        let hue = (8 * h / (6 * c)).clamp(0, 7);
        (4 + hue * 6 + i32::from(2 * c >= max) * 3 + max * 3 / 256) as usize
    }

    fn arr(f: &[u8]) -> &[u8; FRAME_BYTES] {
        f.try_into().unwrap()
    }

    fn scanned(f: &[u8]) -> (Scan, [u8; PIXELS]) {
        let mut l = [0; PIXELS];
        (scan(arr(f), &mut l), l)
    }

    #[test]
    fn hue_bin_is_exact() {
        for c in 1..=255 {
            for h in 0..6 * c {
                assert_eq!(hue_bin(h, c), 8 * h / (6 * c), "h {h}, c {c}");
            }
        }
    }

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
    fn bins_equal_the_reference() {
        for r in (0..=255).step_by(3) {
            for g in (0..=255).step_by(3) {
                for b in 0..=255 {
                    let bin = hsv_bin(r, g, b);
                    assert!(bin < HIST_BINS);
                    assert_eq!(bin, hsv_bin_reference(r, g, b), "({r}, {g}, {b})");
                }
            }
        }
    }

    #[test]
    fn conversions() {
        assert_eq!(ycbcr(255, 255, 255), (255, 128, 128));
        assert_eq!(ycbcr(0, 0, 0), (0, 128, 128));
        assert_eq!(ycbcr(0, 0, 255), (29, 255, 107));
        assert_eq!(ycbcr(255, 0, 0).2, 255);
    }

    #[test]
    fn histogram_sums_to_one() {
        let mut h = [0.0; HIST_BINS];
        scanned(&testsig::solid([255, 0, 0])).0.histogram(&mut h);
        assert_eq!(h[9], 1.0);
        scanned(&testsig::noise_frame(3)).0.histogram(&mut h);
        assert!((h.iter().sum::<f32>() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn layout_halves() {
        let mut l = [0.0; LAYOUT_LEN];
        scanned(&testsig::halves([255; 3], [0; 3])).0.layout(&mut l);
        for cell in 0..16 {
            let want = if cell < 8 { 1.0 } else { 0.0 };
            assert_eq!(l[cell * 3], want, "cell {cell}");
            assert!((l[cell * 3 + 1] - 128.0 / 255.0).abs() < 1e-6);
        }
    }

    #[test]
    fn tone_values() {
        let t = scanned(&testsig::solid([128; 3])).0.tone();
        assert!(
            (t[0] - 0.502).abs() < 1e-3 && t[1] == 0.0 && t[2] == 0.0,
            "{t:?}"
        );
        let t = scanned(&testsig::halves([255; 3], [0; 3])).0.tone();
        assert!((t[1] - 0.996).abs() < 1e-3, "{t:?}");
        let t = scanned(&testsig::solid([200, 0, 0])).0.tone();
        assert!((t[2] - 1.0).abs() < 1e-6, "{t:?}");
    }

    /// The three passes as first written: histogram, layout and tone each
    /// walking the frame on their own.
    fn reference(rgb: &[u8]) -> ([f32; HIST_BINS], [f32; LAYOUT_LEN], [f32; 3], Vec<u8>) {
        let mut counts = [0u32; HIST_BINS];
        let mut sums = [0u32; LAYOUT_LEN];
        let mut luma = Vec::new();
        let mut sat = 0.0f64;
        for (i, px) in rgb.chunks_exact(3).enumerate() {
            let (r, g, b) = (px[0], px[1], px[2]);
            counts[hsv_bin_reference(r, g, b)] += 1;
            let (x, y) = (i % FRAME_WIDTH, i / FRAME_WIDTH);
            let cell = (y / CELL_H).min(GRID - 1) * GRID + (x / CELL_W).min(GRID - 1);
            let (yy, cb, cr) = ycbcr(r, g, b);
            luma.push(yy);
            for (k, v) in [yy, cb, cr].into_iter().enumerate() {
                sums[cell * 3 + k] += u32::from(v);
            }
            let max = r.max(g).max(b);
            let min = r.min(g).min(b);
            sat += if max == 0 {
                0.0
            } else {
                f64::from(max - min) / f64::from(max)
            };
        }
        let n = PIXELS as f64;
        let mean = luma.iter().map(|&y| f64::from(y)).sum::<f64>() / n;
        let var = luma
            .iter()
            .map(|&y| (f64::from(y) - mean).powi(2))
            .sum::<f64>()
            / n;
        let hist = counts.map(|c| c as f32 / PIXELS as f32);
        let layout = sums.map(|s| s as f32 / (CELL_W * CELL_H * 255) as f32);
        let tone = [
            (mean / 255.0) as f32,
            (var.sqrt() / 128.0) as f32,
            (sat / n) as f32,
        ];
        (hist, layout, tone, luma)
    }

    fn check(f: &[u8]) {
        let (s, l) = scanned(f);
        let (hist, layout, tone, luma) = reference(f);
        let (mut h, mut lay) = ([0.0; HIST_BINS], [0.0; LAYOUT_LEN]);
        s.histogram(&mut h);
        s.layout(&mut lay);
        assert_eq!(h, hist);
        assert_eq!(lay, layout);
        assert_eq!(l.as_slice(), luma.as_slice());
        for (a, b) in s.tone().iter().zip(&tone) {
            assert!((a - b).abs() < 1e-5, "{a} vs {b}");
        }
    }

    proptest::proptest! {
        #[test]
        fn one_pass_equals_three(seed in 0u64..10_000) {
            check(&testsig::noise_frame(seed));
            check(&testsig::scene(seed as usize % 50, seed));
        }
    }
}
