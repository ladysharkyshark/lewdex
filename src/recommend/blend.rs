//! One score per pair of files, blended from every similarity family both
//! files have.
//!
//! Families are metadata (here) and mediasig's visual, container and audio
//! (from the features store, #67/#68). A family either side lacks is left out
//! and the others' weights are scaled up to fill its share, so a photo isn't
//! punished for having no audio and a file the features pass hasn't reached
//! yet still ranks on its metadata.

use mediasig::Family;

/// How much each family counts. Only ratios matter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Weights {
    pub metadata: f32,
    /// The visual, container and audio weights, and mediasig's own group
    /// weights within each.
    pub signatures: mediasig::Weights,
}

impl Default for Weights {
    /// The plan's 0.6 metadata, 0.25 visual, 0.15 audio.
    fn default() -> Self {
        Self::from_families(0.6, 0.25, 0.15)
    }
}

impl Weights {
    /// Weights from the three families the plan names. mediasig scores the
    /// container (geometry, duration, motion) on its own; it takes a fifth of
    /// the visual share, as in mediasig's defaults (0.2 visual, 0.05
    /// container).
    pub fn from_families(metadata: f32, visual: f32, audio: f32) -> Self {
        Self {
            metadata,
            signatures: mediasig::Weights {
                families: [visual * 0.8, visual * 0.2, audio],
                ..mediasig::Weights::default()
            },
        }
    }

    /// `REC_FAMILY_WEIGHTS`: `metadata,visual,audio`, each a finite number
    /// of at least 0, not all 0.
    pub fn parse(v: &str) -> Result<Self, String> {
        let [m, vis, a] = parse_list::<3>(v)?;
        Ok(Self::from_families(m, vis, a))
    }

    pub(super) fn signature(&self, f: Family) -> f32 {
        self.signatures
            .families
            .get(f as usize)
            .copied()
            .unwrap_or(0.0)
    }
}

/// Parses `N` comma-separated weights: finite, at least 0, not all 0.
pub fn parse_list<const N: usize>(v: &str) -> Result<[f32; N], String> {
    let parts: Vec<&str> = v.split(',').map(str::trim).collect();
    if parts.len() != N {
        return Err(format!(
            "expected {N} comma-separated numbers, got {}",
            parts.len()
        ));
    }
    let mut out = [0.0; N];
    for (slot, part) in out.iter_mut().zip(parts) {
        let w: f32 = part
            .parse()
            .map_err(|_| format!("{part:?} is not a number"))?;
        if !w.is_finite() || w < 0.0 {
            return Err(format!("{part:?} must be a finite number of at least 0"));
        }
        *slot = w;
    }
    if out.iter().all(|&w| w == 0.0) {
        return Err("at least one weight must be above 0".into());
    }
    Ok(out)
}

/// The similarity of one candidate to the query in each family: `None`
/// where either side lacks the family.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Scores {
    /// Cosine of the metadata vectors, in `[0, 1]` (the vectors have no
    /// negative entries).
    pub metadata: Option<f32>,
    /// mediasig's per-family cosines, each in `[-1, 1]` (its values are
    /// standardised, so unlike files point apart).
    pub signatures: mediasig::Scores,
}

impl Scores {
    /// The weighted mean over the families present, or `None` if there are
    /// none (or every present family weighs 0).
    pub fn blend(&self, w: &Weights) -> Option<f32> {
        let families = Family::ALL
            .into_iter()
            .map(|f| (self.signatures.get(f), w.signature(f)));
        let (mut sum, mut total) = (0.0f32, 0.0f32);
        for (score, weight) in std::iter::once((self.metadata, w.metadata)).chain(families) {
            if let Some(s) = score
                && weight > 0.0
            {
                sum += weight * s;
                total += weight;
            }
        }
        (total > 0.0).then(|| sum / total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn defaults_are_the_plan_weights() {
        let w = Weights::default();
        assert!(close(w.metadata, 0.6));
        let [v, c, a] = w.signatures.families;
        assert!(close(v + c, 0.25), "visual and container share 0.25");
        assert!(close(a, 0.15));
        assert!(close(v, 0.2) && close(c, 0.05), "mediasig's own split");
    }

    #[test]
    fn metadata_alone_is_its_own_score() {
        let s = Scores {
            metadata: Some(0.42),
            ..Scores::default()
        };
        assert!(close(s.blend(&Weights::default()).unwrap(), 0.42));
    }

    #[test]
    fn no_families_no_score() {
        assert_eq!(Scores::default().blend(&Weights::default()), None);
    }

    #[test]
    fn every_family_counts_by_its_weight() {
        let s = Scores {
            metadata: Some(1.0),
            signatures: mediasig::Scores {
                visual: Some(0.5),
                container: Some(0.0),
                audio: Some(-1.0),
            },
        };
        // (0.6·1 + 0.2·0.5 + 0.05·0 + 0.15·−1) / 1.0
        assert!(close(s.blend(&Weights::default()).unwrap(), 0.55));
    }

    #[test]
    fn a_missing_family_spreads_its_weight_over_the_rest() {
        // A photo: no audio. Metadata and visual keep their 0.6 : 0.2 ratio.
        let s = Scores {
            metadata: Some(0.0),
            signatures: mediasig::Scores {
                visual: Some(1.0),
                ..mediasig::Scores::default()
            },
        };
        assert!(close(s.blend(&Weights::default()).unwrap(), 0.2 / 0.8));
    }

    #[test]
    fn a_zero_weight_family_is_ignored() {
        let w = Weights::from_families(1.0, 0.0, 0.0);
        let s = Scores {
            metadata: Some(0.3),
            signatures: mediasig::Scores {
                visual: Some(1.0),
                container: Some(1.0),
                audio: Some(1.0),
            },
        };
        assert!(close(s.blend(&w).unwrap(), 0.3));
        let only_visual = Scores {
            signatures: s.signatures,
            ..Scores::default()
        };
        assert_eq!(only_visual.blend(&w), None);
    }

    #[test]
    fn parses_family_weights() {
        let w = Weights::parse(" 1, 0.5 ,0").unwrap();
        assert!(close(w.metadata, 1.0));
        assert!(close(
            w.signatures.families[0] + w.signatures.families[1],
            0.5
        ));
        assert!(close(w.signatures.families[2], 0.0));
        for bad in [
            "", "1,2", "1,2,3,4", "a,1,1", "-1,1,1", "inf,1,1", "NaN,1,1", "0,0,0",
        ] {
            assert!(Weights::parse(bad).is_err(), "{bad:?} accepted");
        }
    }
}
