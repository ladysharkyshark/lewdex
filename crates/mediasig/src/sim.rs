//! Comparing signatures: library statistics, queries, scores and top-k.

use std::cmp::Ordering;

use crate::layout::{AUDIO, CONTAINER, DIMS, GROUP_OF, Group, VISUAL};
use crate::stats::Running;
use crate::{Family, Signature};

/// How much each group of dimensions and each family counts.
///
/// A group's weight is shared evenly by its dimensions, so the 52 histogram
/// bins don't outvote the 9 edge values just by being more numerous. Family
/// weights blend the per-family cosines into one score.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Weights {
    /// The weight of each group, indexed by `Group as usize`. Only ratios
    /// within a family matter.
    pub groups: [f32; Group::ALL.len()],
    /// The weight of each family's cosine in the blended score, indexed by
    /// `Family as usize`.
    pub families: [f32; Family::ALL.len()],
}

impl Default for Weights {
    /// Equal groups within each family; visual 0.2, container 0.05 and audio
    /// 0.15, the plan's 0.25 visual to 0.15 audio.
    fn default() -> Self {
        Self {
            groups: [1.0; Group::ALL.len()],
            families: [0.2, 0.05, 0.15],
        }
    }
}

impl Weights {
    /// The weight of each value byte: its group's weight over the group's
    /// size.
    fn per_dim(&self) -> [f32; DIMS] {
        let mut sizes = [0u16; Group::ALL.len()];
        for g in GROUP_OF {
            if let Some(n) = sizes.get_mut(g as usize) {
                *n = n.saturating_add(1);
            }
        }
        GROUP_OF.map(|g| {
            let w = self.groups.get(g as usize).copied().unwrap_or(0.0);
            let n = sizes.get(g as usize).copied().unwrap_or(1).max(1);
            if w.is_finite() {
                w.max(0.0) / f32::from(n)
            } else {
                0.0
            }
        })
    }

    fn family(&self, f: Family) -> f32 {
        self.families
            .get(f as usize)
            .copied()
            .filter(|w| w.is_finite())
            .unwrap_or(0.0)
            .max(0.0)
    }
}

/// The byte span of a family.
const fn span(f: Family) -> std::ops::Range<usize> {
    match f {
        Family::Visual => VISUAL,
        Family::Container => CONTAINER,
        Family::Audio => AUDIO,
    }
}

/// The cosine of each family between a query and one signature: `None` when
/// either side lacks the family or it carries no information.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Scores {
    /// Visual cosine, in `[-1, 1]`.
    pub visual: Option<f32>,
    /// Container cosine, in `[-1, 1]`.
    pub container: Option<f32>,
    /// Audio cosine, in `[-1, 1]`.
    pub audio: Option<f32>,
}

impl Scores {
    /// The score of one family.
    #[must_use]
    pub fn get(&self, f: Family) -> Option<f32> {
        match f {
            Family::Visual => self.visual,
            Family::Container => self.container,
            Family::Audio => self.audio,
        }
    }

    /// The weighted mean of the families both sides have, in `[-1, 1]`, or
    /// `None` if they share none (or all shared families weigh 0).
    #[must_use]
    pub fn blend(&self, weights: &Weights) -> Option<f32> {
        let (mut sum, mut total) = (0.0, 0.0);
        for f in Family::ALL {
            if let Some(s) = self.get(f) {
                let w = weights.family(f);
                sum += w * s;
                total += w;
            }
        }
        (total > 0.0).then(|| sum / total)
    }
}

/// A set of signatures of one kind (videos, or photos) with the statistics
/// that make comparing them fair.
///
/// Every dimension is standardised by its mean and spread over the rows that
/// have its family, so a dimension that barely varies does not drown out one
/// that does, and a dimension that never varies drops out entirely. Rows are
/// numbered from 0 in the order given; the caller keeps the mapping from row
/// to file.
///
/// Building costs two passes over the rows. Rebuild after a batch of changes
/// rather than after every file.
///
/// ```
/// use mediasig::{Index, Signature};
///
/// # let sigs = vec![Signature::EMPTY; 3];
/// let index: Index = sigs.into_iter().collect();
/// let query = index.query(&index.signatures()[0]);
/// let best = index.rank::<20>(&query, |row| row == 0);
/// for (score, row) in best.into_sorted() {
///     println!("row {row}: {score}");
/// }
/// ```
#[derive(Debug, Clone)]
pub struct Index {
    rows: Vec<Signature>,
    weights: Weights,
    omega: [f32; DIMS],
    mean: [f32; DIMS],
    spread: [f32; DIMS],
    /// `‖z_b‖_ω` per row and family; 0 where the family is absent.
    norms: Vec<[f32; Family::ALL.len()]>,
}

impl Index {
    /// Builds an index over `rows` with `weights`.
    #[must_use]
    pub fn new(rows: Vec<Signature>, weights: Weights) -> Self {
        let omega = weights.per_dim();
        let mut acc = [Running::EMPTY; DIMS];
        for row in &rows {
            for f in Family::ALL {
                if !row.has(f) {
                    continue;
                }
                let s = span(f);
                if let (Some(acc), Some(bytes)) = (acc.get_mut(s.clone()), row.as_bytes().get(s)) {
                    for (a, &q) in acc.iter_mut().zip(bytes) {
                        a.push(f64::from(q));
                    }
                }
            }
        }
        #[expect(clippy::cast_possible_truncation, reason = "byte statistics fit f32")]
        let mean = acc.map(|a| a.mean() as f32);
        #[expect(clippy::cast_possible_truncation, reason = "byte statistics fit f32")]
        let spread = acc.map(|a| a.spread() as f32);
        let mut index = Self {
            rows,
            weights,
            omega,
            mean,
            spread,
            norms: Vec::new(),
        };
        index.norms = index.rows.iter().map(|r| index.norms_of(r)).collect();
        index
    }

    /// The weighted length of a signature's standardised values, per family.
    fn norms_of(&self, sig: &Signature) -> [f32; Family::ALL.len()] {
        Family::ALL.map(|f| {
            if !sig.has(f) {
                return 0.0;
            }
            let z = self.standardised(sig);
            let s = span(f);
            let sum: f32 = z
                .get(s.clone())
                .unwrap_or_default()
                .iter()
                .zip(self.omega.get(s).unwrap_or_default())
                .map(|(z, w)| w * z * z)
                .sum();
            sum.sqrt()
        })
    }

    /// `(q - mean) / spread` per dimension, 0 where the spread is 0.
    fn standardised(&self, sig: &Signature) -> [f32; DIMS] {
        let mut z = [0.0; DIMS];
        for (((z, &q), &m), &s) in z
            .iter_mut()
            .zip(sig.as_bytes())
            .zip(&self.mean)
            .zip(&self.spread)
        {
            *z = if s > 0.0 { (f32::from(q) - m) / s } else { 0.0 };
        }
        z
    }

    /// The number of rows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// True if there are no rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The rows, in order.
    #[must_use]
    pub fn signatures(&self) -> &[Signature] {
        &self.rows
    }

    /// The weights the index was built with.
    #[must_use]
    pub fn weights(&self) -> &Weights {
        &self.weights
    }

    /// A query for files like `sig`. `sig` need not be in the index.
    #[must_use]
    pub fn query(&self, sig: &Signature) -> Query {
        self.profile([(sig, 1.0)])
    }

    /// A query for a taste profile: the weighted sum of the given files'
    /// standardised values, each first scaled to unit length per family so
    /// that no one file dominates by being unusual. Weights may be negative
    /// (a dislike pushes away).
    #[must_use]
    pub fn profile<'a, I: IntoIterator<Item = (&'a Signature, f32)>>(&self, items: I) -> Query {
        let mut a = [0.0f32; DIMS];
        let mut present = 0u8;
        for (sig, w) in items {
            if !w.is_finite() || w == 0.0 {
                continue;
            }
            let z = self.standardised(sig);
            let norms = self.norms_of(sig);
            for f in Family::ALL {
                let n = norms.get(f as usize).copied().unwrap_or(0.0);
                if !sig.has(f) || n <= 0.0 {
                    continue;
                }
                present |= f.bit();
                let s = span(f);
                if let (Some(a), Some(z)) = (a.get_mut(s.clone()), z.get(s)) {
                    for (a, z) in a.iter_mut().zip(z) {
                        *a += w * z / n;
                    }
                }
            }
        }
        Query::fold(self, &a, present)
    }

    /// The per-family cosines of every row against `query`, in row order.
    pub fn scores<'s>(&'s self, query: &'s Query) -> impl ExactSizeIterator<Item = Scores> + 's {
        self.rows
            .iter()
            .zip(&self.norms)
            .map(move |(row, norms)| query.score(row, norms))
    }

    /// The `K` rows with the highest blended score (see [`Scores::blend`]),
    /// leaving out rows for which `skip` returns true and rows that share no
    /// family with the query.
    pub fn rank<const K: usize>(
        &self,
        query: &Query,
        mut skip: impl FnMut(u32) -> bool,
    ) -> TopK<K> {
        let mut top = TopK::new();
        for (row, s) in (0u32..).zip(self.scores(query)) {
            if skip(row) {
                continue;
            }
            if let Some(score) = s.blend(&self.weights) {
                top.offer(score, row);
            }
        }
        top
    }
}

impl FromIterator<Signature> for Index {
    /// An index with the default [`Weights`].
    fn from_iter<I: IntoIterator<Item = Signature>>(iter: I) -> Self {
        Self::new(iter.into_iter().collect(), Weights::default())
    }
}

/// A query with the library statistics folded in: scoring a row is one dot
/// product of `f32` weights with the row's raw bytes per family.
#[derive(Debug, Clone)]
pub struct Query {
    alpha: [f32; DIMS],
    beta: [f32; Family::ALL.len()],
    len: [f32; Family::ALL.len()],
}

impl Query {
    /// Folds a standardised query vector `a` (per family) into weights.
    fn fold(index: &Index, a: &[f32; DIMS], present: u8) -> Self {
        let mut alpha = [0.0; DIMS];
        for (((al, &a), &w), &s) in alpha.iter_mut().zip(a).zip(&index.omega).zip(&index.spread) {
            *al = if s > 0.0 { w * a / s } else { 0.0 };
        }
        let mut beta = [0.0; Family::ALL.len()];
        let mut len = [0.0; Family::ALL.len()];
        for f in Family::ALL {
            if present & f.bit() == 0 {
                continue;
            }
            let s = span(f);
            let al = alpha.get(s.clone()).unwrap_or_default();
            let b: f32 = al
                .iter()
                .zip(index.mean.get(s.clone()).unwrap_or_default())
                .map(|(a, m)| a * m)
                .sum();
            let l: f32 = a
                .get(s.clone())
                .unwrap_or_default()
                .iter()
                .zip(index.omega.get(s).unwrap_or_default())
                .map(|(a, w)| w * a * a)
                .sum();
            if let (Some(bd), Some(ld)) = (beta.get_mut(f as usize), len.get_mut(f as usize)) {
                *bd = b;
                *ld = l.sqrt();
            }
        }
        Self { alpha, beta, len }
    }

    /// True if the query carries information in family `f`.
    #[must_use]
    pub fn has(&self, f: Family) -> bool {
        self.len.get(f as usize).is_some_and(|&l| l > 0.0)
    }

    fn score(&self, row: &Signature, norms: &[f32; Family::ALL.len()]) -> Scores {
        let bytes = row.as_bytes();
        let one = |f: Family| -> Option<f32> {
            let i = f as usize;
            let len = self.len.get(i).copied().unwrap_or(0.0);
            let norm = norms.get(i).copied().unwrap_or(0.0);
            if !row.has(f) || len <= 0.0 || norm <= 0.0 {
                return None;
            }
            let s = span(f);
            let dot: f32 = self
                .alpha
                .get(s.clone())
                .unwrap_or_default()
                .iter()
                .zip(bytes.get(s).unwrap_or_default())
                .map(|(a, &q)| a * f32::from(q))
                .sum();
            let beta = self.beta.get(i).copied().unwrap_or(0.0);
            Some(((dot - beta) / (len * norm)).clamp(-1.0, 1.0))
        };
        Scores {
            visual: one(Family::Visual),
            container: one(Family::Container),
            audio: one(Family::Audio),
        }
    }
}

/// The `K` best `(score, row)` pairs seen, without allocating.
///
/// Kept as a min-heap whose root is the weakest pair kept, so a candidate
/// that doesn't beat it costs one comparison. Higher scores are better; equal
/// scores prefer the lower row, so results never depend on order of arrival
/// beyond that. NaN scores are ignored.
#[derive(Debug, Clone)]
pub struct TopK<const K: usize> {
    items: [(f32, u32); K],
    len: usize,
}

/// True if `a` ranks above `b`.
fn better(a: (f32, u32), b: (f32, u32)) -> bool {
    match a.0.total_cmp(&b.0) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => a.1 < b.1,
    }
}

impl<const K: usize> Default for TopK<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const K: usize> TopK<K> {
    /// Empty.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            items: [(0.0, 0); K],
            len: 0,
        }
    }

    /// The number of pairs kept, at most `K`.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// True if nothing was kept.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The weakest score kept once `K` are kept: anything not above it would
    /// be turned away.
    #[must_use]
    pub fn threshold(&self) -> Option<f32> {
        (self.len == K && K > 0).then(|| self.items.first().map_or(f32::NEG_INFINITY, |i| i.0))
    }

    /// Considers one pair.
    pub fn offer(&mut self, score: f32, row: u32) {
        if score.is_nan() {
            return;
        }
        let item = (score, row);
        if self.len < K {
            if let Some(slot) = self.items.get_mut(self.len) {
                *slot = item;
            }
            self.sift_up(self.len);
            self.len = self.len.saturating_add(1);
        } else if let Some(root) = self.items.first_mut()
            && better(item, *root)
        {
            *root = item;
            self.sift_down(0);
        }
    }

    #[expect(clippy::arithmetic_side_effects, reason = "0 < i < K")]
    fn sift_up(&mut self, mut i: usize) {
        while i > 0 {
            let parent = (i - 1) / 2;
            match (self.items.get(i).copied(), self.items.get(parent).copied()) {
                (Some(child), Some(up)) if better(up, child) => {
                    self.items.swap(i, parent);
                    i = parent;
                }
                _ => break,
            }
        }
    }

    #[expect(
        clippy::arithmetic_side_effects,
        reason = "i < K, so 2i + 2 cannot overflow"
    )]
    fn sift_down(&mut self, mut i: usize) {
        loop {
            let (l, r) = (2 * i + 1, 2 * i + 2);
            let mut worst = i;
            for c in [l, r] {
                if c < self.len
                    && let (Some(&ci), Some(&wi)) = (self.items.get(c), self.items.get(worst))
                    && better(wi, ci)
                {
                    worst = c;
                }
            }
            if worst == i {
                break;
            }
            self.items.swap(i, worst);
            i = worst;
        }
    }

    /// The kept pairs, best first.
    #[must_use]
    pub fn into_sorted(mut self) -> impl ExactSizeIterator<Item = (f32, u32)> {
        let kept = self.items.get_mut(..self.len).unwrap_or_default();
        kept.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        self.items.into_iter().take(self.len)
    }
}

impl<const K: usize> Extend<(f32, u32)> for TopK<K> {
    fn extend<I: IntoIterator<Item = (f32, u32)>>(&mut self, iter: I) {
        for (score, row) in iter {
            self.offer(score, row);
        }
    }
}

impl<const K: usize> FromIterator<(f32, u32)> for TopK<K> {
    fn from_iter<I: IntoIterator<Item = (f32, u32)>>(iter: I) -> Self {
        let mut top = Self::new();
        top.extend(iter);
        top
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{PRESENCE, SIGNATURE_LEN};
    use proptest::prelude::*;

    fn sig(bytes: &[u8; DIMS], presence: u8) -> Signature {
        let mut b = [0u8; SIGNATURE_LEN];
        b[..DIMS].copy_from_slice(bytes);
        b[PRESENCE] = presence;
        Signature::from_bytes(b)
    }

    /// The weighted cosine straight from the definition, per family.
    fn slow(index: &Index, a: &Signature, b: &Signature, f: Family) -> Option<f32> {
        if !a.has(f) || !b.has(f) {
            return None;
        }
        let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
        for d in span(f) {
            let s = f64::from(index.spread[d]);
            if s == 0.0 {
                continue;
            }
            let m = f64::from(index.mean[d]);
            let w = f64::from(index.omega[d]);
            let za = (f64::from(a.as_bytes()[d]) - m) / s;
            let zb = (f64::from(b.as_bytes()[d]) - m) / s;
            dot += w * za * zb;
            na += w * za * za;
            nb += w * zb * zb;
        }
        if na == 0.0 || nb == 0.0 {
            return None;
        }
        Some((dot / (na.sqrt() * nb.sqrt())) as f32)
    }

    fn arb_sig() -> impl Strategy<Value = Signature> {
        (proptest::collection::vec(any::<u8>(), DIMS), 0u8..8)
            .prop_map(|(v, p)| sig(&v.try_into().unwrap(), p))
    }

    proptest! {
        #[test]
        fn fast_equals_slow(rows in proptest::collection::vec(arb_sig(), 2..12), q in arb_sig()) {
            let index = Index::new(rows, Weights::default());
            let query = index.query(&q);
            for (row, s) in index.signatures().iter().zip(index.scores(&query)) {
                for f in Family::ALL {
                    let want = slow(&index, &q, row, f);
                    let got = s.get(f);
                    match (want, got) {
                        (Some(w), Some(g)) => prop_assert!((w - g).abs() < 1e-4, "{f:?}: {w} vs {g}"),
                        (None, None) => {}
                        // Rounding can leave a nearly empty family on either side of zero.
                        (w, g) => prop_assert!(w.unwrap_or(0.0).abs() < 1e-3 || g.unwrap_or(0.0).abs() < 1e-3, "{f:?}: {w:?} vs {g:?}"),
                    }
                }
            }
        }

        #[test]
        fn top_k_equals_sorting(scores in proptest::collection::vec(-10i32..10, 0..60)) {
            let pairs: Vec<(f32, u32)> = scores.iter().zip(0u32..).map(|(&s, r)| (s as f32, r)).collect();
            let mut want = pairs.clone();
            want.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            want.truncate(5);
            // Arrival order must not matter.
            let top: TopK<5> = pairs.iter().rev().copied().collect();
            prop_assert_eq!(top.into_sorted().collect::<Vec<_>>(), want);
        }
    }

    #[test]
    fn self_and_mirror() {
        let a = sig(&std::array::from_fn(|i| (i * 7 % 256) as u8), 0b111);
        let b = sig(&std::array::from_fn(|i| 255 - (i * 7 % 256) as u8), 0b111);
        let index = Index::new(vec![a, b], Weights::default());
        let s: Vec<Scores> = index.scores(&index.query(&a)).collect();
        for f in Family::ALL {
            assert!((s[0].get(f).unwrap() - 1.0).abs() < 1e-5, "{f:?}");
            assert!((s[1].get(f).unwrap() + 1.0).abs() < 1e-5, "{f:?}");
        }
        assert!((s[0].blend(index.weights()).unwrap() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn missing_families_are_skipped() {
        let full = sig(&std::array::from_fn(|i| (i * 13 % 256) as u8), 0b111);
        let other = sig(&std::array::from_fn(|i| (i * 29 % 256) as u8), 0b111);
        let mute = sig(
            &std::array::from_fn(|i| (i * 31 % 256) as u8),
            Family::Visual.bit(),
        );
        let index = Index::new(vec![full, other, mute], Weights::default());
        let q = index.query(&full);
        let s: Vec<Scores> = index.scores(&q).collect();
        assert!(s[2].visual.is_some());
        assert!(s[2].audio.is_none() && s[2].container.is_none());
        // The blend uses only what both have.
        assert_eq!(s[2].blend(index.weights()), s[2].visual);
        let silent_query = index.query(&mute);
        assert!(!silent_query.has(Family::Audio));
        assert!(index.scores(&silent_query).all(|s| s.audio.is_none()));
    }

    #[test]
    fn constant_dimensions_drop_out() {
        let mut a = [100u8; DIMS];
        let mut b = [100u8; DIMS];
        a[0] = 10;
        b[0] = 200;
        let index = Index::new(vec![sig(&a, 1), sig(&b, 1)], Weights::default());
        assert_eq!(index.spread[1], 0.0);
        let s: Vec<Scores> = index.scores(&index.query(&sig(&a, 1))).collect();
        assert!((s[0].visual.unwrap() - 1.0).abs() < 1e-6);
        assert!((s[1].visual.unwrap() + 1.0).abs() < 1e-6);
    }

    #[test]
    fn empty_and_degenerate() {
        let index: Index = std::iter::empty().collect();
        assert!(index.is_empty());
        let q = index.query(&Signature::EMPTY);
        assert_eq!(index.rank::<3>(&q, |_| false).len(), 0);
        // One row: every spread is 0, so nothing can be compared.
        let one: Index = [sig(&[9; DIMS], 0b111)].into_iter().collect();
        let q = one.query(&one.signatures()[0]);
        assert!(one.scores(&q).all(|s| s == Scores::default()));
    }

    #[test]
    fn profile_of_one_is_a_query() {
        let rows: Vec<Signature> = (0..6u8)
            .map(|k| {
                sig(
                    &std::array::from_fn(|i| (i as u8).wrapping_mul(k + 3) ^ k),
                    0b111,
                )
            })
            .collect();
        let index = Index::new(rows.clone(), Weights::default());
        let a: Vec<Scores> = index.scores(&index.query(&rows[2])).collect();
        let b: Vec<Scores> = index.scores(&index.profile([(&rows[2], 2.5)])).collect();
        for (x, y) in a.iter().zip(&b) {
            for f in Family::ALL {
                assert!((x.get(f).unwrap() - y.get(f).unwrap()).abs() < 1e-5);
            }
        }
        // Liking one file and disliking another ranks the liked one first
        // and the disliked one last.
        let p = index.profile([(&rows[1], 1.0), (&rows[4], -1.0)]);
        let ranked: Vec<u32> = index
            .rank::<6>(&p, |_| false)
            .into_sorted()
            .map(|(_, r)| r)
            .collect();
        assert_eq!(ranked.first(), Some(&1));
        assert_eq!(ranked.last(), Some(&4));
        // Zero and NaN weights are ignored.
        let none = index.profile([(&rows[1], 0.0), (&rows[2], f32::NAN)]);
        assert!(Family::ALL.iter().all(|&f| !none.has(f)));
    }

    #[test]
    fn rank_skips() {
        let rows: Vec<Signature> = (0..10u8)
            .map(|k| {
                sig(
                    &std::array::from_fn(|i| (i as u8).wrapping_mul(k + 1)),
                    0b111,
                )
            })
            .collect();
        let index: Index = rows.iter().copied().collect();
        let q = index.query(&rows[3]);
        let top: Vec<(f32, u32)> = index.rank::<4>(&q, |_| false).into_sorted().collect();
        assert_eq!(top[0].1, 3);
        assert!((top[0].0 - 1.0).abs() < 1e-5);
        let top: Vec<u32> = index
            .rank::<4>(&q, |r| r == 3)
            .into_sorted()
            .map(|(_, r)| r)
            .collect();
        assert!(!top.contains(&3));
        assert_eq!(top.len(), 4);
    }

    #[test]
    fn top_k_edges() {
        let mut t = TopK::<3>::new();
        assert_eq!(t.threshold(), None);
        t.extend([(1.0, 0), (f32::NAN, 1), (3.0, 2)]);
        assert_eq!(t.len(), 2);
        t.offer(2.0, 3);
        assert_eq!(t.threshold(), Some(1.0));
        t.offer(2.0, 1);
        assert_eq!(
            t.clone().into_sorted().collect::<Vec<_>>(),
            [(3.0, 2), (2.0, 1), (2.0, 3)]
        );
        t.offer(0.5, 9);
        assert_eq!(t.threshold(), Some(2.0));
        let zero: TopK<0> = [(1.0, 1)].into_iter().collect();
        assert!(zero.is_empty());
        assert_eq!(zero.threshold(), None);
    }

    #[test]
    fn weights() {
        let w = Weights::default().per_dim();
        assert!((w[0] * 52.0 - 1.0).abs() < 1e-6);
        assert!((w[100] * 9.0 - 1.0).abs() < 1e-6);
        let mut bad = Weights::default();
        bad.groups[0] = f32::NAN;
        bad.groups[1] = -1.0;
        let w = bad.per_dim();
        assert_eq!(w[0], 0.0);
        assert_eq!(w[52], 0.0);
        let s = Scores {
            visual: Some(1.0),
            container: None,
            audio: Some(-1.0),
        };
        let b = s.blend(&Weights::default()).unwrap();
        assert!((b - (0.2 - 0.15) / 0.35).abs() < 1e-6);
        assert_eq!(Scores::default().blend(&Weights::default()), None);
    }
}
