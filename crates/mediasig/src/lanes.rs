//! Reductions written so that LLVM vectorises them.
//!
//! A plain `iter().sum()` over `f32` must add in order, because float
//! addition is not associative, so it runs one add at a time. These helpers
//! keep eight independent partial sums instead, which the compiler maps onto
//! SIMD registers, and add the eight at the end. The result can differ from
//! the in-order sum in the last bits.

const LANES: usize = 8;

#[inline]
fn finish(acc: [f32; LANES]) -> f32 {
    let [a, b, c, d, e, f, g, h] = acc;
    ((a + e) + (b + f)) + ((c + g) + (d + h))
}

/// Both slices cut to the shorter length.
#[inline]
fn same_len<'a, 'b, A, B>(a: &'a [A], b: &'b [B]) -> (&'a [A], &'b [B]) {
    let n = a.len().min(b.len());
    (
        a.get(..n).unwrap_or_default(),
        b.get(..n).unwrap_or_default(),
    )
}

/// `Σ a[i] * b[i]` over the shorter of the two.
#[inline]
#[must_use]
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    let (a, b) = same_len(a, b);
    let mut acc = [0.0f32; LANES];
    let (ca, cb) = (a.chunks_exact(LANES), b.chunks_exact(LANES));
    let tail: f32 = ca
        .remainder()
        .iter()
        .zip(cb.remainder())
        .map(|(x, y)| x * y)
        .sum();
    for (x, y) in ca.zip(cb) {
        for ((s, x), y) in acc.iter_mut().zip(x).zip(y) {
            *s += x * y;
        }
    }
    finish(acc) + tail
}

/// `Σ a[i] * b[i]` over the shorter of the two, with `b` as bytes.
#[inline]
#[must_use]
pub fn dot_u8(a: &[f32], b: &[u8]) -> f32 {
    let (a, b) = same_len(a, b);
    let mut acc = [0.0f32; LANES];
    let (ca, cb) = (a.chunks_exact(LANES), b.chunks_exact(LANES));
    let tail: f32 = ca
        .remainder()
        .iter()
        .zip(cb.remainder())
        .map(|(x, &y)| x * f32::from(y))
        .sum();
    for (x, y) in ca.zip(cb) {
        for ((s, x), &y) in acc.iter_mut().zip(x).zip(y) {
            *s += x * f32::from(y);
        }
    }
    finish(acc) + tail
}

/// `Σ x[i]`.
#[inline]
#[must_use]
pub fn sum(xs: &[f32]) -> f32 {
    let mut acc = [0.0f32; LANES];
    let chunks = xs.chunks_exact(LANES);
    let tail: f32 = chunks.remainder().iter().sum();
    for c in chunks {
        for (s, x) in acc.iter_mut().zip(c) {
            *s += x;
        }
    }
    finish(acc) + tail
}

/// `Σ x[i]²`.
#[inline]
#[must_use]
pub fn sum_sq(xs: &[f32]) -> f32 {
    dot(xs, xs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn agree_with_plain_sums(
            a in proptest::collection::vec(-100f32..100.0, 0..300),
            b in proptest::collection::vec(0u8..=255, 0..300),
        ) {
            let bf: Vec<f32> = b.iter().map(|&x| f32::from(x)).collect();
            let plain_dot: f64 = a.iter().zip(&bf).map(|(x, y)| f64::from(*x) * f64::from(*y)).sum();
            let tol = 1e-3 * (1.0 + a.iter().map(|x| x.abs()).sum::<f32>() * 255.0);
            prop_assert!((f64::from(dot_u8(&a, &b)) - plain_dot).abs() < f64::from(tol));
            prop_assert!((f64::from(dot(&a, &bf)) - plain_dot).abs() < f64::from(tol));
            let plain_sum: f64 = a.iter().map(|&x| f64::from(x)).sum();
            prop_assert!((f64::from(sum(&a)) - plain_sum).abs() < 1e-2);
            let plain_sq: f64 = a.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
            prop_assert!((f64::from(sum_sq(&a)) - plain_sq).abs() < 1e-5 * (1.0 + plain_sq));
        }
    }

    #[test]
    fn exact_small_cases() {
        assert_eq!(sum(&[]), 0.0);
        assert_eq!(sum(&[1.0; 17]), 17.0);
        assert_eq!(dot(&[2.0; 9], &[3.0; 9]), 54.0);
        assert_eq!(dot(&[2.0; 9], &[3.0; 5]), 30.0);
        assert_eq!(dot_u8(&[0.5; 20], &[4; 19]), 38.0);
    }
}
