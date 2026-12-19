//! Per-card reasons behind `REC_DEBUG` (#68), for tuning the weights on a
//! real library. Only admins ever see them.
//!
//! A reason is computed on request for the cards of one page, never stored,
//! and a For you reason only ever reaches the user it was built for.

use std::fmt;

use mediasig::Family;

use super::{
    blend::{Scores, Weights},
    metadata::Field,
};

/// Why one card is where it is.
#[derive(Clone, Debug, PartialEq)]
pub struct Why {
    /// The score the card was ranked by.
    pub score: f32,
    /// Its similarity in each family (`None`: either side lacks it).
    pub families: Scores,
    /// What For you multiplied a positive score by (liked or recently
    /// logged files are pushed down); 1 when nothing was.
    pub factor: f32,
    /// What it shares most with the query (or the user's taste).
    pub strongest: Option<Strongest>,
}

/// The single biggest contributor to a card's score.
#[derive(Clone, Debug, PartialEq)]
pub enum Strongest {
    /// A metadata feature both sides have; the one adding most to the
    /// metadata cosine.
    Feature { field: Field, text: Box<str> },
    /// No metadata feature is shared: the family adding most to the blend.
    Family(Family),
}

impl Why {
    /// A reason from the family scores. `shared` is the strongest shared
    /// metadata feature, if any; without one, the family that adds most
    /// (weight × score, above 0) is named instead.
    pub fn new(
        score: f32,
        families: Scores,
        factor: f32,
        shared: Option<(Field, &str)>,
        weights: &Weights,
    ) -> Self {
        let strongest = match shared {
            Some((field, text)) => Some(Strongest::Feature {
                field,
                text: text.into(),
            }),
            None => Family::ALL
                .into_iter()
                .filter_map(|f| Some((f, families.signatures.get(f)? * weights.signature(f))))
                .filter(|&(_, c)| c > 0.0)
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(f, _)| Strongest::Family(f)),
        };
        Self {
            score,
            families,
            factor,
            strongest,
        }
    }
}

fn family_name(f: Family) -> &'static str {
    match f {
        Family::Visual => "visual",
        Family::Container => "container",
        Family::Audio => "audio",
    }
}

impl fmt::Display for Why {
    /// For example: `0.412 · metadata 0.50 · visual 0.31 · container – ·
    /// audio 0.12 · ×0.5 · tag "blonde"`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let score = |f: &mut fmt::Formatter<'_>, name: &str, s: Option<f32>| match s {
            Some(s) => write!(f, " · {name} {s:.2}"),
            None => write!(f, " · {name} –"),
        };
        write!(f, "{:.3}", self.score)?;
        score(f, "metadata", self.families.metadata)?;
        for fam in Family::ALL {
            score(f, family_name(fam), self.families.signatures.get(fam))?;
        }
        if self.factor < 1.0 {
            write!(f, " · ×{}", self.factor)?;
        }
        match &self.strongest {
            Some(Strongest::Feature { field, text }) => write!(f, " · {} {text:?}", field.label()),
            Some(Strongest::Family(fam)) => write!(f, " · most alike: {}", family_name(*fam)),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scores(metadata: Option<f32>, v: Option<f32>, c: Option<f32>, a: Option<f32>) -> Scores {
        Scores {
            metadata,
            signatures: mediasig::Scores {
                visual: v,
                container: c,
                audio: a,
            },
        }
    }

    #[test]
    fn a_shared_feature_is_named() {
        let w = Why::new(
            0.4,
            scores(Some(0.5), Some(0.25), None, Some(-0.1)),
            1.0,
            Some((Field::Tag, "blonde")),
            &Weights::default(),
        );
        assert_eq!(
            w.to_string(),
            "0.400 · metadata 0.50 · visual 0.25 · container – · audio -0.10 · tag \"blonde\""
        );
    }

    #[test]
    fn without_a_shared_feature_the_biggest_family_is_named() {
        // Audio scores higher, but visual weighs more: 0.2·0.6 > 0.15·0.7.
        let s = scores(None, Some(0.6), Some(0.9), Some(0.7));
        let w = Why::new(0.6, s, 0.5, None, &Weights::default());
        assert_eq!(w.strongest, Some(Strongest::Family(Family::Visual)));
        assert!(w.to_string().ends_with(" · ×0.5 · most alike: visual"));
        let nothing = Why::new(
            -0.1,
            scores(Some(0.0), Some(-0.2), None, None),
            1.0,
            None,
            &Weights::default(),
        );
        assert_eq!(nothing.strongest, None);
    }
}
