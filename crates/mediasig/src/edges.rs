//! Edge orientation histogram and edge density (Sobel on the Y plane).

use crate::visual::{FRAME_HEIGHT, FRAME_WIDTH};

/// Orientation bins, centred on 0°, 22.5°, …, 157.5°.
pub(crate) const ORIENTATIONS: usize = 8;
/// Values per frame: 8 orientation bins and the edge density.
pub(crate) const EDGE_LEN: usize = ORIENTATIONS + 1;

/// A magnitude above this counts toward edge density: 10% of the largest
/// possible Sobel magnitude, 4·255·√2.
pub(crate) const DENSITY_THRESHOLD: f32 = 0.1 * 4.0 * 255.0 * std::f32::consts::SQRT_2;

/// tan(11.25°), tan(33.75°), tan(56.25°) and tan(78.75°) times 10,000.
const TAN_EDGES: [i32; 4] = [1989, 6682, 14966, 50273];

/// The Sobel gradient at interior pixel `(x, y)` of a 64×40 plane, or `None`
/// on the border.
#[must_use]
#[inline]
#[expect(clippy::arithmetic_side_effects, reason = "sums of 8 bytes times 2")]
pub fn sobel(luma: &[u8], x: usize, y: usize) -> Option<(i32, i32)> {
    if x == 0 || y == 0 || x + 1 >= FRAME_WIDTH || y + 1 >= FRAME_HEIGHT {
        return None;
    }
    let at = |dx: usize, dy: usize| -> Option<i32> {
        luma.get((y + dy - 1) * FRAME_WIDTH + x + dx - 1)
            .map(|&v| i32::from(v))
    };
    let (a, b, c) = (at(0, 0)?, at(1, 0)?, at(2, 0)?);
    let (d, f) = (at(0, 1)?, at(2, 1)?);
    let (g, h, i) = (at(0, 2)?, at(1, 2)?, at(2, 2)?);
    let gx = (c + 2 * f + i) - (a + 2 * d + g);
    let gy = (g + 2 * h + i) - (a + 2 * b + c);
    Some((gx, gy))
}

/// The orientation bin, 0 to 7, of a gradient. A gradient and its opposite
/// are the same edge, and no trigonometry is needed: `|gy|` is compared with
/// `|gx|` times the tangents of the bin edges.
#[must_use]
#[inline]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "|g| <= 1020, times 50,273 fits in i32"
)]
pub fn orientation_bin(gx: i32, gy: i32) -> usize {
    let (gx, gy) = if gy < 0 || (gy == 0 && gx < 0) {
        (-gx, -gy)
    } else {
        (gx, gy)
    };
    let (ax, ay) = (gx.abs(), gy);
    let step = TAN_EDGES.iter().filter(|&&t| ay * 10_000 > ax * t).count();
    if gx >= 0 {
        step
    } else {
        (ORIENTATIONS - step) % ORIENTATIONS
    }
}

/// The gradient magnitude.
#[must_use]
#[inline]
#[expect(
    clippy::cast_precision_loss,
    clippy::arithmetic_side_effects,
    reason = "below 2^21"
)]
pub fn magnitude(gx: i32, gy: i32) -> f32 {
    ((gx * gx + gy * gy) as f32).sqrt()
}

/// Interior pixels per row.
const SPAN: usize = FRAME_WIDTH - 2;

/// The magnitude-weighted orientation histogram (summing to 1, or all 0 for
/// a flat frame) followed by the fraction of interior pixels whose magnitude
/// is above 10% of the largest possible (`4·255·√2`). `luma` must be one 64×40 plane; anything
/// else gives all zeros.
///
/// Works a row at a time: the gradients of a row are computed from three
/// neighbouring rows into small arrays, then their magnitudes in a separate
/// loop that the compiler vectorises, and only then binned.
pub fn edges(luma: &[u8], out: &mut [f32; EDGE_LEN]) {
    *out = [0.0; EDGE_LEN];
    if luma.len() != FRAME_WIDTH * FRAME_HEIGHT {
        return;
    }
    let mut bins = [0.0f32; ORIENTATIONS];
    let mut strong = 0u32;
    let (mut gx, mut gy, mut mag) = ([0i32; SPAN], [0i32; SPAN], [0.0f32; SPAN]);
    let rows = luma.chunks_exact(FRAME_WIDTH);
    for ((up, mid), down) in rows.clone().zip(rows.clone().skip(1)).zip(rows.skip(2)) {
        let triples = up.windows(3).zip(mid.windows(3)).zip(down.windows(3));
        for (((gx, gy), ((u, m), d)), _) in
            gx.iter_mut().zip(gy.iter_mut()).zip(triples).zip(0..SPAN)
        {
            if let (&[a, b, c], &[dd, _, f], &[g, h, i]) = (u, m, d) {
                let [a, b, c, dd, f, g, h, i] = [a, b, c, dd, f, g, h, i].map(i32::from);
                #[expect(clippy::arithmetic_side_effects, reason = "sums of 8 bytes times 2")]
                {
                    *gx = (c + 2 * f + i) - (a + 2 * dd + g);
                    *gy = (g + 2 * h + i) - (a + 2 * b + c);
                }
            }
        }
        for ((m, &x), &y) in mag.iter_mut().zip(&gx).zip(&gy) {
            *m = magnitude(x, y);
        }
        for ((&m, &x), &y) in mag.iter().zip(&gx).zip(&gy) {
            strong = strong.saturating_add(u32::from(m > DENSITY_THRESHOLD));
            if let Some(bin) = bins.get_mut(orientation_bin(x, y)) {
                *bin += m;
            }
        }
    }
    let total: f32 = bins.iter().sum();
    let (hist, density) = out.split_at_mut(ORIENTATIONS);
    if total > 0.0 {
        for (o, b) in hist.iter_mut().zip(&bins) {
            *o = b / total;
        }
    }
    if let Some(d) = density.first_mut() {
        #[expect(clippy::cast_precision_loss, reason = "2,356 pixels")]
        let frac = strong as f32 / (SPAN * (FRAME_HEIGHT - 2)) as f32;
        *d = frac;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::colour::ycbcr;
    use crate::testsig;

    fn luma(rgb: &[u8]) -> Vec<u8> {
        rgb.chunks_exact(3)
            .map(|p| ycbcr(p[0], p[1], p[2]).0)
            .collect()
    }

    /// The first, plain version: one pixel at a time through `sobel`.
    fn edges_reference(luma: &[u8], out: &mut [f32; EDGE_LEN]) {
        let mut bins = [0.0f32; ORIENTATIONS];
        let mut strong = 0u32;
        let mut interior = 0u32;
        for y in 1..FRAME_HEIGHT - 1 {
            for x in 1..FRAME_WIDTH - 1 {
                let Some((gx, gy)) = sobel(luma, x, y) else {
                    continue;
                };
                interior += 1;
                let m = magnitude(gx, gy);
                if m > DENSITY_THRESHOLD {
                    strong += 1;
                }
                bins[orientation_bin(gx, gy)] += m;
            }
        }
        let total: f32 = bins.iter().sum();
        for (o, b) in out.iter_mut().zip(&bins) {
            *o = if total > 0.0 { b / total } else { 0.0 };
        }
        out[8] = if interior == 0 {
            0.0
        } else {
            strong as f32 / interior as f32
        };
    }

    proptest::proptest! {
        #[test]
        fn rows_equal_reference(seed in 0u64..1000, smooth in 0usize..4) {
            // Noise, or noise blurred into broader edges.
            let mut l: Vec<u8> = luma(&testsig::noise_frame(seed));
            for _ in 0..smooth {
                l = (0..l.len()).map(|i| u16::midpoint(u16::from(l[i]), u16::from(l[(i + 1) % l.len()])) as u8).collect();
            }
            let (mut a, mut b) = ([0.0; EDGE_LEN], [0.0; EDGE_LEN]);
            edges(&l, &mut a);
            edges_reference(&l, &mut b);
            proptest::prop_assert_eq!(a, b);
        }
    }

    #[test]
    fn wrong_plane_size() {
        let mut e = [1.0; EDGE_LEN];
        edges(&[0; 100], &mut e);
        assert_eq!(e, [0.0; EDGE_LEN]);
    }

    #[test]
    fn bins() {
        assert_eq!(orientation_bin(1, 0), 0);
        assert_eq!(orientation_bin(0, 1), 4);
        assert_eq!(orientation_bin(1, 1), 2);
        assert_eq!(orientation_bin(-1, 1), 6);
        assert_eq!(orientation_bin(-1, 0), 0);
        assert_eq!(orientation_bin(0, -1), 4);
        assert_eq!(orientation_bin(-1, -1), 2);
        assert_eq!(orientation_bin(10, 1), 0);
        assert_eq!(orientation_bin(-10, 1), 0);
        assert_eq!(orientation_bin(2, 1), 1);
        assert_eq!(orientation_bin(-2, 1), 7);
    }

    #[test]
    fn bins_match_atan2() {
        for gx in -60..=60 {
            for gy in -60..=60 {
                if gx == 0 && gy == 0 {
                    continue;
                }
                let deg = f64::from(gy)
                    .atan2(f64::from(gx))
                    .to_degrees()
                    .rem_euclid(180.0);
                // Skip angles within a hair of a bin edge.
                let off = (deg + 11.25).rem_euclid(22.5);
                if !(0.01..=22.49).contains(&off) {
                    continue;
                }
                let want = (((deg + 11.25) / 22.5).floor() as usize) % 8;
                assert_eq!(orientation_bin(gx, gy), want, "({gx}, {gy}) at {deg}°");
            }
        }
    }

    #[test]
    fn stripes() {
        let mut e = [0.0; EDGE_LEN];
        edges(&luma(&testsig::stripes(true, 8)), &mut e);
        assert!((e[0] - 1.0).abs() < 1e-6, "{e:?}");
        assert!(e[8] > 0.0);
        edges(&luma(&testsig::stripes(false, 8)), &mut e);
        assert!((e[4] - 1.0).abs() < 1e-6, "{e:?}");
    }

    #[test]
    fn flat_frame() {
        let mut e = [1.0; EDGE_LEN];
        edges(&luma(&testsig::solid([90, 120, 30])), &mut e);
        assert_eq!(e, [0.0; EDGE_LEN]);
    }

    #[test]
    fn border_has_no_gradient() {
        let l = vec![0u8; 2560];
        assert_eq!(sobel(&l, 0, 5), None);
        assert_eq!(sobel(&l, 63, 5), None);
        assert_eq!(sobel(&l, 5, 39), None);
        assert_eq!(sobel(&l, 5, 5), Some((0, 0)));
        assert_eq!(sobel(&l[..10], 5, 5), None);
    }
}
