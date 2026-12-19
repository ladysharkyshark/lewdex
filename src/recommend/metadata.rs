//! The metadata family: one sparse TF-IDF vector per file.
//!
//! Features are a file's tags, performers, every level of its studio and
//! collection chains, and the words of its title and description, each
//! folded with [`TextFold`] so case and accents don't split them. A feature
//! is its field plus its folded text, so a tag and a performer with the same
//! name stay apart.
//!
//! A feature's weight in a file is `field weight × tf × idf`:
//!
//! - curated fields (tags, performers, studios, collections) count once per
//!   file (`tf = 1`); words count `1 + ln(times in the file)`;
//! - `idf = ln(N / df)` over the whole library, so a feature every file has
//!   counts for nothing and a rare one for a lot;
//! - a word in only one file, or in more than half the library, counts for
//!   nothing either (it can't link two files, or it links everything).
//!
//! Similarity is the cosine of two vectors, in `[0, 1]`.

use std::collections::HashMap;

use crate::{
    index::FileId,
    library::Kind,
    search::doc::SearchDoc,
    text::{TextFold, Tokenizer, WordTokenizer},
};

/// Where a feature comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Field {
    Tag,
    Performer,
    Studio,
    Collection,
    TitleWord,
    DescriptionWord,
}

impl Field {
    pub const ALL: [Field; 6] = [
        Field::Tag,
        Field::Performer,
        Field::Studio,
        Field::Collection,
        Field::TitleWord,
        Field::DescriptionWord,
    ];

    /// What the field is called on a debug line.
    pub const fn label(self) -> &'static str {
        match self {
            Field::Tag => "tag",
            Field::Performer => "performer",
            Field::Studio => "studio",
            Field::Collection => "collection",
            Field::TitleWord => "title word",
            Field::DescriptionWord => "description word",
        }
    }

    const fn is_word(self) -> bool {
        matches!(self, Field::TitleWord | Field::DescriptionWord)
    }
}

/// How much each [`Field`] counts, in [`Field::ALL`] order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FieldWeights(pub [f32; Field::ALL.len()]);

impl Default for FieldWeights {
    /// Curated fields above words: tags and performers 1, studios and
    /// collections 0.7, title words 0.5, description words 0.3.
    fn default() -> Self {
        Self([1.0, 1.0, 0.7, 0.7, 0.5, 0.3])
    }
}

impl FieldWeights {
    /// `REC_FIELD_WEIGHTS`: six comma-separated weights in [`Field::ALL`]
    /// order.
    pub fn parse(v: &str) -> Result<Self, String> {
        super::blend::parse_list(v).map(Self)
    }

    fn of(&self, f: Field) -> f32 {
        self.0.get(f as usize).copied().unwrap_or(0.0)
    }
}

type TermId = u32;

/// One file's features before IDF: `(term, field weight × tf)`, sorted by
/// term.
#[derive(Clone, Debug)]
struct Entry {
    kind: Kind,
    terms: Box<[(TermId, f32)]>,
}

/// A user's taste in the metadata family, from [`MetaVectors::profile`].
#[derive(Clone, Default)]
pub struct MetaProfile {
    terms: HashMap<TermId, f32>,
    norm: f32,
}

impl MetaProfile {
    /// Whether the profile points anywhere (some signal file had features).
    pub fn is_empty(&self) -> bool {
        self.norm <= 0.0
    }
}

impl std::fmt::Debug for MetaProfile {
    // A profile is built from private signals: never print it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MetaProfile(..)")
    }
}

/// Every file's metadata vector, with the library statistics (document
/// frequencies, IDF) that weigh them.
///
/// [`MetaVectors::set`] updates one file; [`MetaVectors::refresh`] then
/// recomputes the IDF and every vector's length, once per batch of changes.
#[derive(Debug, Default)]
pub struct MetaVectors {
    weights: FieldWeights,
    /// Term ids by text, one map per field (so lookups need no key
    /// allocation).
    terms: [HashMap<Box<str>, TermId>; Field::ALL.len()],
    field_of: Vec<Field>,
    df: Vec<u32>,
    /// Files with each term (in no particular order).
    postings: Vec<Vec<FileId>>,
    files: Vec<Option<Entry>>,
    len: usize,
    /// Per term, recomputed by `refresh`; 0 for filtered words.
    idf: Vec<f32>,
    /// Per file slot, recomputed by `refresh`.
    norms: Vec<f32>,
}

impl MetaVectors {
    pub fn new(weights: FieldWeights) -> Self {
        Self {
            weights,
            ..Self::default()
        }
    }

    /// Files known (with or without features).
    pub fn len(&self) -> usize {
        self.len
    }

    /// Stores, replaces or (with `None`) forgets one file. Call
    /// [`MetaVectors::refresh`] after a batch.
    pub fn set(&mut self, id: FileId, doc: Option<&SearchDoc<'_>>) {
        let slot = id.0 as usize;
        if self.files.len() <= slot {
            self.files.resize_with(slot + 1, || None);
        }
        if let Some(old) = self.files.get_mut(slot).and_then(Option::take) {
            self.len -= 1;
            for &(t, _) in &old.terms {
                let t = t as usize;
                if let Some(df) = self.df.get_mut(t) {
                    *df -= 1;
                }
                if let Some(p) = self.postings.get_mut(t)
                    && let Some(at) = p.iter().position(|&f| f == id)
                {
                    p.swap_remove(at);
                }
            }
        }
        let Some(doc) = doc else { return };
        let terms = self.features(doc);
        for &(t, _) in &terms {
            let t = t as usize;
            self.df[t] += 1;
            self.postings[t].push(id);
        }
        self.files[slot] = Some(Entry {
            kind: doc.kind,
            terms: terms.into_boxed_slice(),
        });
        self.len += 1;
    }

    /// Recomputes the IDF of every term and the length of every vector.
    pub fn refresh(&mut self) {
        let n = self.len as f32;
        self.idf = self
            .df
            .iter()
            .zip(&self.field_of)
            .map(|(&df, &field)| {
                let filtered = field.is_word() && (df < 2 || df as f32 * 2.0 > n);
                if df == 0 || filtered {
                    0.0
                } else {
                    (n / df as f32).ln()
                }
            })
            .collect();
        self.norms = self
            .files
            .iter()
            .map(|e| {
                e.as_ref().map_or(0.0, |e| {
                    e.terms
                        .iter()
                        .map(|&(t, w)| (w * self.idf_of(t)).powi(2))
                        .sum::<f32>()
                        .sqrt()
                })
            })
            .collect();
    }

    /// The file's kind, if known.
    pub fn kind(&self, id: FileId) -> Option<Kind> {
        Some(self.entry(id)?.kind)
    }

    /// Whether the file has a usable metadata vector: at least one feature
    /// that counts. Files without one lack the metadata family.
    pub fn has_vector(&self, id: FileId) -> bool {
        self.norm(id) > 0.0
    }

    /// Every known file of `kind`.
    pub fn files_of(&self, kind: Kind) -> impl Iterator<Item = FileId> + '_ {
        (0u32..)
            .zip(&self.files)
            .filter_map(move |(i, e)| (e.as_ref()?.kind == kind).then_some(FileId(i)))
    }

    /// The cosine of `id` with every other file that shares a feature with
    /// it (all others score 0). Unordered.
    pub fn similar(&self, id: FileId) -> HashMap<FileId, f32> {
        let mut dots: HashMap<FileId, f32> = HashMap::new();
        let (Some(entry), qn) = (self.entry(id), self.norm(id)) else {
            return dots;
        };
        if qn <= 0.0 {
            return dots;
        }
        for &(t, w) in &entry.terms {
            let idf = self.idf_of(t);
            if idf <= 0.0 {
                continue;
            }
            let q = w * idf;
            let Some(posting) = self.postings.get(t as usize) else {
                continue;
            };
            for &other in posting {
                if other == id {
                    continue;
                }
                let Some(ow) = self.weight_in(other, t) else {
                    continue;
                };
                *dots.entry(other).or_default() += q * ow * idf;
            }
        }
        dots.retain(|&other, dot| {
            let n = self.norm(other);
            if n > 0.0 {
                *dot = (*dot / (qn * n)).clamp(0.0, 1.0);
            }
            n > 0.0
        });
        dots
    }

    /// A taste profile: the weighted sum of the given files' vectors, each
    /// first scaled to unit length so no file counts for more just by
    /// having more features. Weights may be negative (a dislike points
    /// away). Files without a usable vector add nothing.
    pub fn profile(&self, files: impl IntoIterator<Item = (FileId, f32)>) -> MetaProfile {
        let mut terms: HashMap<TermId, f32> = HashMap::new();
        for (id, w) in files {
            let n = self.norm(id);
            let Some(entry) = self.entry(id) else {
                continue;
            };
            if n <= 0.0 || !w.is_finite() || w == 0.0 {
                continue;
            }
            for &(t, tw) in &entry.terms {
                let idf = self.idf_of(t);
                if idf > 0.0 {
                    *terms.entry(t).or_default() += w * tw * idf / n;
                }
            }
        }
        terms.retain(|_, v| *v != 0.0);
        let norm = terms.values().map(|v| v * v).sum::<f32>().sqrt();
        MetaProfile { terms, norm }
    }

    /// The cosine of `profile` with every file that shares a feature with
    /// it, in `[-1, 1]` (all others score 0). Unordered.
    pub fn profile_scores(&self, profile: &MetaProfile) -> HashMap<FileId, f32> {
        let mut dots: HashMap<FileId, f32> = HashMap::new();
        if profile.norm <= 0.0 {
            return dots;
        }
        for (&t, &p) in &profile.terms {
            let idf = self.idf_of(t);
            let Some(posting) = self.postings.get(t as usize) else {
                continue;
            };
            for &file in posting {
                if let Some(w) = self.weight_in(file, t) {
                    *dots.entry(file).or_default() += p * w * idf;
                }
            }
        }
        dots.retain(|&file, dot| {
            let n = self.norm(file);
            if n > 0.0 {
                *dot = (*dot / (profile.norm * n)).clamp(-1.0, 1.0);
            }
            n > 0.0
        });
        dots
    }

    /// The feature adding most to the cosine of `a` and `b`, if they share
    /// one that counts. Ties go to the feature seen first.
    pub fn strongest_shared(&self, a: FileId, b: FileId) -> Option<(Field, &str)> {
        let mut best: Option<(f32, TermId)> = None;
        for &(t, w) in &self.entry(a)?.terms {
            let idf = self.idf_of(t);
            if idf <= 0.0 {
                continue;
            }
            let Some(ow) = self.weight_in(b, t) else {
                continue;
            };
            let c = w * ow * idf * idf;
            if best.is_none_or(|(b, _)| c > b) {
                best = Some((c, t));
            }
        }
        self.term(best?.1)
    }

    /// The feature of `file` adding most to its cosine with `profile`, if
    /// one adds anything (a feature the profile points away from never
    /// counts).
    pub fn strongest_in_profile(
        &self,
        profile: &MetaProfile,
        file: FileId,
    ) -> Option<(Field, &str)> {
        let mut best: Option<(f32, TermId)> = None;
        for &(t, w) in &self.entry(file)?.terms {
            let Some(&p) = profile.terms.get(&t) else {
                continue;
            };
            let c = p * w * self.idf_of(t);
            if c > 0.0 && best.is_none_or(|(b, _)| c > b) {
                best = Some((c, t));
            }
        }
        self.term(best?.1)
    }

    /// A feature's field and text. Looks through the field's terms, so it
    /// is only for the few lookups of a debug line.
    fn term(&self, t: TermId) -> Option<(Field, &str)> {
        let field = *self.field_of.get(t as usize)?;
        self.terms[field as usize]
            .iter()
            .find(|&(_, &id)| id == t)
            .map(|(text, _)| (field, &**text))
    }

    fn entry(&self, id: FileId) -> Option<&Entry> {
        self.files.get(id.0 as usize)?.as_ref()
    }

    fn norm(&self, id: FileId) -> f32 {
        self.norms.get(id.0 as usize).copied().unwrap_or(0.0)
    }

    fn idf_of(&self, t: TermId) -> f32 {
        self.idf.get(t as usize).copied().unwrap_or(0.0)
    }

    fn weight_in(&self, id: FileId, t: TermId) -> Option<f32> {
        let terms = &self.entry(id)?.terms;
        let at = terms.binary_search_by_key(&t, |&(x, _)| x).ok()?;
        Some(terms.get(at)?.1)
    }

    fn intern(&mut self, field: Field, text: &str) -> TermId {
        let map = &mut self.terms[field as usize];
        if let Some(&t) = map.get(text) {
            return t;
        }
        let t = TermId::try_from(self.field_of.len()).expect("fewer than 2^32 distinct features");
        map.insert(text.into(), t);
        self.field_of.push(field);
        self.df.push(0);
        self.postings.push(Vec::new());
        t
    }

    /// A file's features with their weights before IDF, sorted by term.
    fn features(&mut self, doc: &SearchDoc<'_>) -> Vec<(TermId, f32)> {
        let mut counts: HashMap<TermId, u32> = HashMap::new();
        let curated = [
            (Field::Tag, &doc.tags),
            (Field::Performer, &doc.performers),
            (Field::Studio, &doc.studios),
            (Field::Collection, &doc.collections),
        ];
        for (field, values) in curated {
            for v in values.iter() {
                let folded = TextFold.fold(v.trim());
                if !folded.is_empty() {
                    let t = self.intern(field, &folded);
                    counts.insert(t, 1);
                }
            }
        }
        let words = [
            (Field::TitleWord, doc.title),
            (Field::DescriptionWord, doc.description),
        ];
        for (field, text) in words {
            for token in WordTokenizer::new().tokens(text.unwrap_or("")) {
                let t = self.intern(field, &token.text);
                *counts.entry(t).or_default() += 1;
            }
        }
        let mut out: Vec<(TermId, f32)> = counts
            .into_iter()
            .map(|(t, tf)| {
                let field = self.field_of[t as usize];
                let tf = if field.is_word() {
                    1.0 + (tf as f32).ln()
                } else {
                    1.0
                };
                (t, self.weights.of(field) * tf)
            })
            .filter(|&(_, w)| w > 0.0)
            .collect();
        out.sort_unstable_by_key(|&(t, _)| t);
        out
    }
}
