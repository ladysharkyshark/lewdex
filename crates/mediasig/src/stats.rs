//! Running mean and spread (Welford's online algorithm).
//!
//! Every per-file value in a signature is the mean or the spread (population
//! standard deviation) of a stream that is seen once. The accumulator keeps
//! only the numbers needed for Welford's online algorithm.

/// `N` running accumulators fed together, one array of values at a time.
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
            let mut set = RunningSet::<1>::new();
            for &x in &xs {
                set.push(&[x]);
            }
            #[expect(clippy::cast_precision_loss)]
            let n = xs.len() as f64;
            let mean = xs.iter().sum::<f64>() / n;
            let var = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n;
            let tol = 1e-9 * (1.0 + mean.abs() + var.sqrt());
            prop_assert!((set.means()[0] - mean).abs() < tol);
            prop_assert!((set.spreads()[0] - var.sqrt()).abs() < tol);
        }
    }
}
