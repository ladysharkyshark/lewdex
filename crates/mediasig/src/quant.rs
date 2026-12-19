//! Mapping each value into one byte over a fixed range.

/// The shaping applied to a value before it is mapped into its range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// Used as is.
    Linear,
    /// Square-rooted first. Histogram bins use this: most bins hold small
    /// fractions, and the square root gives them more of the 256 steps (it
    /// also makes the dot product of two histograms their Bhattacharyya
    /// coefficient).
    Sqrt,
}

/// The fixed range of one dimension.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Range {
    /// The value stored as 0, after shaping.
    pub lo: f32,
    /// The value stored as 255, after shaping.
    pub hi: f32,
    /// The shaping applied first.
    pub shape: Shape,
}

impl Range {
    /// A linear range.
    #[must_use]
    pub const fn linear(lo: f32, hi: f32) -> Self {
        Self {
            lo,
            hi,
            shape: Shape::Linear,
        }
    }

    /// A square-rooted range from 0 to 1, for histogram bins.
    pub const HISTOGRAM: Self = Self {
        lo: 0.0,
        hi: 1.0,
        shape: Shape::Sqrt,
    };

    /// A linear range from 0 to 1.
    pub const UNIT: Self = Self::linear(0.0, 1.0);

    /// A linear range from 0 to 0.5: the largest spread values in `[0, 1]`
    /// can have.
    pub const UNIT_SPREAD: Self = Self::linear(0.0, 0.5);
}

/// Maps `v` into a byte. Values outside the range are clamped, and NaN
/// becomes 0.
#[must_use]
#[inline]
pub fn quantise(v: f32, r: Range) -> u8 {
    let v = match r.shape {
        Shape::Linear => v,
        Shape::Sqrt => v.max(0.0).sqrt(),
    };
    let t = ((v - r.lo) / (r.hi - r.lo)).clamp(0.0, 1.0);
    // `as` saturates and maps NaN to 0; t is in [0, 255] here anyway.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "t * 255 is in [0, 255] or NaN, which `as` maps to 0"
    )]
    let q = (t * 255.0).round() as u8;
    q
}

/// The value a byte stands for, after shaping: at most half a step,
/// `(hi - lo) / 510`, from the value that was quantised (if it was in range).
#[must_use]
#[inline]
pub fn dequantise(q: u8, r: Range) -> f32 {
    r.lo + f32::from(q) * (r.hi - r.lo) / 255.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn known_values() {
        assert_eq!(quantise(0.5, Range::UNIT), 128);
        assert_eq!(quantise(0.25, Range::HISTOGRAM), 128);
        assert_eq!(quantise(-3.0, Range::UNIT), 0);
        assert_eq!(quantise(2.0, Range::UNIT), 255);
        assert_eq!(quantise(f32::NAN, Range::UNIT), 0);
        assert_eq!(quantise(f32::NAN, Range::HISTOGRAM), 0);
        assert_eq!(quantise(-1.0, Range::HISTOGRAM), 0);
        assert_eq!(quantise(-80.0, Range::linear(-80.0, 0.0)), 0);
        assert_eq!(quantise(0.0, Range::linear(-80.0, 0.0)), 255);
        assert_eq!(dequantise(0, Range::linear(-1.0, 1.0)), -1.0);
        assert_eq!(dequantise(255, Range::linear(-1.0, 1.0)), 1.0);
    }

    proptest! {
        #[test]
        fn within_half_a_step(lo in -100f32..100.0, width in 0.01f32..100.0, t in 0f32..=1.0) {
            let r = Range::linear(lo, lo + width);
            let v = lo + t * width;
            let back = dequantise(quantise(v, r), r);
            prop_assert!((back - v).abs() <= width / 510.0 * 1.001 + 1e-5);
        }

        #[test]
        fn monotonic(a in -2f32..2.0, b in -2f32..2.0) {
            let (a, b) = if a <= b { (a, b) } else { (b, a) };
            prop_assert!(quantise(a, Range::UNIT) <= quantise(b, Range::UNIT));
            prop_assert!(quantise(a, Range::HISTOGRAM) <= quantise(b, Range::HISTOGRAM));
        }
    }
}
