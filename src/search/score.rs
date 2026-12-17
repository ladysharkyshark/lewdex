//! Scoring one term's match in one file.

use super::{
    doc::{Field, FieldMask},
    matcher::Quality,
};

/// One expanded query term found in one file.
#[derive(Clone, Copy, Debug)]
pub struct Hit {
    /// Inverse document frequency of the dictionary term that matched.
    pub idf: f32,
    /// Fields the dictionary term occurs in.
    pub fields: FieldMask,
    pub quality: Quality,
}

pub trait Scorer {
    fn score(&self, hit: &Hit) -> f32;
}

/// BM25F-lite: `idf × field weight × match quality`, taking the best field
/// the term occurs in. There is no length normalisation: titles and names
/// are short, and a long description should not drown them out.
#[derive(Clone, Copy, Debug, Default)]
pub struct Bm25fLite;

impl Bm25fLite {
    pub fn weight(field: Field) -> f32 {
        match field {
            Field::Title | Field::Performers => 4.0,
            Field::Studios | Field::Collections | Field::Tags => 3.0,
            Field::Filename => 2.0,
            Field::Description => 1.0,
        }
    }
}

impl Scorer for Bm25fLite {
    fn score(&self, hit: &Hit) -> f32 {
        let weight = hit
            .fields
            .fields()
            .map(Bm25fLite::weight)
            .fold(0.0, f32::max);
        hit.idf * weight * hit.quality.0
    }
}

/// Okapi BM25's idf, which stays positive however common the term is.
pub fn idf(docs: usize, df: usize) -> f32 {
    let (n, df) = (docs as f32, df as f32);
    (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
}
