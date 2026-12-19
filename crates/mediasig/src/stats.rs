//! Running mean and spread (Welford's online algorithm).
//!
//! Every per-file value in a signature is the mean or the spread (population
//! standard deviation) of a stream that is seen once. [`Running`] keeps three
//! numbers per value and never stores the stream, and it stays accurate when
//! the mean is large compared with the spread, unlike a sum and a sum of
//! squares.

/// The running mean and spread of one stream of values.
///
/// The accumulators are `f64`: a two-hour video has about 450,000 audio
/// windows, and `f32` would lose digits in the sum of squared differences.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Running {
    n: u64,
    mean: f64,
    m2: f64,
}

impl Running {
    /// An empty accumulator.
    pub const EMPTY: Self = Self {
        n: 0,
        mean: 0.0,
        m2: 0.0,
    };

    /// Adds one value.
    #[inline]
    pub fn push(&mut self, x: f64) {
        self.n = self.n.saturating_add(1);
        #[expect(clippy::cast_precision_loss, reason = "counts stay far below 2^52")]
        let n = self.n as f64;
        let delta = x - self.mean;
        self.mean += delta / n;
        self.m2 += delta * (x - self.mean);
    }

    /// How many values were added.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.n
    }

    /// The mean, or 0 if nothing was added.
    #[must_use]
    pub fn mean(&self) -> f64 {
        self.mean
    }

    /// The population standard deviation, or 0 if nothing was added.
    #[must_use]
    pub fn spread(&self) -> f64 {
        if self.n == 0 {
            return 0.0;
        }
        #[expect(clippy::cast_precision_loss, reason = "counts stay far below 2^52")]
        let n = self.n as f64;
        // Rounding can leave m2 a hair below zero for a constant stream.
        (self.m2.max(0.0) / n).sqrt()
    }
}

/// `N` [`Running`] accumulators fed together, one array of values at a time.
///
/// The three accumulators are stored as parallel arrays so the update loop
/// runs over contiguous memory.
#[derive(Debug, Clone, PartialEq)]
pub struct RunningSet<const N: usize> {
    n: u64,
    mean: [f64; N],
    m2: [f64; N],
}

impl<const N: usize> Default for RunningSet<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> RunningSet<N> {
    /// An empty set.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            n: 0,
            mean: [0.0; N],
            m2: [0.0; N],
        }
    }

    /// Forgets everything added so far.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Adds one value to each accumulator.
    #[inline]
    pub fn push(&mut self, xs: &[f64; N]) {
        self.n = self.n.saturating_add(1);
        #[expect(clippy::cast_precision_loss, reason = "counts stay far below 2^52")]
        let n = self.n as f64;
        for ((mean, m2), &x) in self.mean.iter_mut().zip(&mut self.m2).zip(xs) {
            let delta = x - *mean;
            *mean += delta / n;
            *m2 += delta * (x - *mean);
        }
    }

    /// How many arrays were added.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.n
    }

    /// The means, all 0 if nothing was added.
    #[must_use]
    pub fn means(&self) -> &[f64; N] {
        &self.mean
    }

    /// The population standard deviations, all 0 if nothing was added.
    #[must_use]
    pub fn spreads(&self) -> [f64; N] {
        if self.n == 0 {
            return [0.0; N];
        }
        #[expect(clippy::cast_precision_loss, reason = "counts stay far below 2^52")]
        let n = self.n as f64;
        self.m2.map(|m2| (m2.max(0.0) / n).sqrt())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn textbook_example() {
        let mut r = Running::EMPTY;
        for x in [2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0] {
            r.push(x);
        }
        assert_eq!(r.count(), 8);
        assert!((r.mean() - 5.0).abs() < 1e-12);
        assert!((r.spread() - 2.0).abs() < 1e-12);
    }

    #[test]
    fn empty_is_zero() {
        assert_eq!(Running::EMPTY.mean(), 0.0);
        assert_eq!(Running::EMPTY.spread(), 0.0);
        assert_eq!(RunningSet::<3>::new().spreads(), [0.0; 3]);
    }

    #[test]
    fn large_constant_has_no_spread() {
        let mut r = Running::EMPTY;
        for _ in 0..1_000_000 {
            r.push(1e9);
        }
        assert_eq!(r.spread(), 0.0);
        assert_eq!(r.mean(), 1e9);
    }

    #[test]
    fn set_matches_singles() {
        let mut set = RunningSet::<2>::new();
        set.push(&[1.0, 10.0]);
        set.push(&[3.0, 30.0]);
        assert_eq!(set.means(), &[2.0, 20.0]);
        assert_eq!(set.spreads(), [1.0, 10.0]);
        set.reset();
        assert_eq!(set.count(), 0);
        assert_eq!(set.means(), &[0.0, 0.0]);
    }

    proptest! {
        #[test]
        fn agrees_with_two_pass(xs in proptest::collection::vec(-1e6f64..1e6, 1..200)) {
            let mut r = Running::EMPTY;
            let mut set = RunningSet::<1>::new();
            for &x in &xs {
                r.push(x);
                set.push(&[x]);
            }
            #[expect(clippy::cast_precision_loss)]
            let n = xs.len() as f64;
            let mean = xs.iter().sum::<f64>() / n;
            let var = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n;
            let tol = 1e-9 * (1.0 + mean.abs() + var.sqrt());
            prop_assert!((r.mean() - mean).abs() < tol);
            prop_assert!((r.spread() - var.sqrt()).abs() < tol);
            prop_assert_eq!(set.means()[0], r.mean());
        }
    }
}
