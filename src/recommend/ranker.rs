//! Ranking candidates against a query file by their blended score.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use crate::{
    index::{FileId, FileRecord},
    mediaid::{MediaId, store::IdStore},
    meta::model::Stamp,
    search::{doc::SearchDoc, live::doc_of},
    text::TextFold,
};

use super::{
    blend::{Scores, Weights},
    explain::Why,
    metadata::{FieldWeights, MetaVectors},
    source::SignatureSet,
};

/// Content IDs of files, from the media ID pass.
pub trait ContentIds: Send + Sync {
    /// The ID of the file at `rel`, if computed for this version of it.
    fn id_of(&self, rel: &str, stamp: Option<Stamp>) -> Option<MediaId>;
    /// Every file with this ID.
    fn rels_of(&self, id: MediaId) -> Vec<String>;
    /// Changes (at least) whenever an ID is added or removed, so cached
    /// results that depend on IDs can be dropped.
    fn generation(&self) -> u64;
}

impl ContentIds for IdStore {
    fn id_of(&self, rel: &str, stamp: Option<Stamp>) -> Option<MediaId> {
        IdStore::id_of(self, rel, stamp)
    }
    fn rels_of(&self, id: MediaId) -> Vec<String> {
        IdStore::rels_of(self, id)
    }
    fn generation(&self) -> u64 {
        // The pass only adds and forgets whole files, so the count moves
        // with every change that matters here.
        self.len() as u64
    }
}

/// What the recommender keeps about one file besides its vector.
#[derive(Debug)]
struct Known {
    rel: Arc<str>,
    stamp: Option<Stamp>,
    /// When the app first saw it (Unix ns), for "newest".
    added: i64,
    /// Its performers and top-level studio, folded, for the per-source cap
    /// on For you.
    sources: Box<[Box<str>]>,
}

/// What the recommender keeps per file: where it is and its metadata
/// vector.
#[derive(Debug, Default)]
pub struct Corpus {
    pub vectors: MetaVectors,
    files: Vec<Option<Known>>,
    by_rel: HashMap<Arc<str>, FileId>,
}

impl Corpus {
    pub fn new(fields: FieldWeights) -> Self {
        Self {
            vectors: MetaVectors::new(fields),
            ..Self::default()
        }
    }

    /// Applies catalogue records (`None`: removed), then refreshes the
    /// library statistics once.
    pub fn apply(&mut self, updates: impl IntoIterator<Item = (FileId, Option<FileRecord>)>) {
        for (id, record) in updates {
            let slot = id.0 as usize;
            if self.files.len() <= slot {
                self.files.resize_with(slot + 1, || None);
            }
            if let Some(old) = self.files[slot].take() {
                self.by_rel.remove(&old.rel);
            }
            let doc = record.as_ref().map(doc_of);
            self.vectors.set(id, doc.as_ref());
            let sources = doc.as_ref().map(sources_of).unwrap_or_default();
            if let Some(r) = record {
                self.by_rel.insert(Arc::clone(&r.rel), id);
                self.files[slot] = Some(Known {
                    rel: r.rel,
                    stamp: r.stamp,
                    added: r.added,
                    sources,
                });
            }
        }
        self.vectors.refresh();
    }

    pub fn id_of(&self, rel: &str) -> Option<FileId> {
        self.by_rel.get(rel).copied()
    }

    fn known(&self, id: FileId) -> Option<&Known> {
        self.files.get(id.0 as usize)?.as_ref()
    }

    pub fn rel(&self, id: FileId) -> Option<&Arc<str>> {
        Some(&self.known(id)?.rel)
    }

    pub(super) fn stamp(&self, id: FileId) -> Option<Stamp> {
        self.known(id)?.stamp
    }

    /// When the app first saw the file (Unix ns); 0 if unknown.
    pub fn added(&self, id: FileId) -> i64 {
        self.known(id).map_or(0, |k| k.added)
    }

    /// The file's performers and top-level studio, folded.
    pub fn sources(&self, id: FileId) -> &[Box<str>] {
        self.known(id).map_or(&[], |k| &k.sources)
    }
}

/// The performers and the top-level studio of a file, each folded and
/// marked with what it is, so a performer and a studio of the same name
/// stay apart.
fn sources_of(doc: &SearchDoc<'_>) -> Box<[Box<str>]> {
    let mut out: Vec<Box<str>> = doc
        .performers
        .iter()
        .map(|p| TextFold.fold(p.trim()))
        .filter(|p| !p.is_empty())
        .map(|p| format!("performer:{p}").into_boxed_str())
        .collect();
    if let Some(s) = doc.studios.first() {
        let s = TextFold.fold(s.trim());
        if !s.is_empty() {
            out.push(format!("studio:{s}").into_boxed_str());
        }
    }
    out.sort_unstable();
    out.dedup();
    out.into_boxed_slice()
}

/// Picks the files most like a given one.
pub trait Ranker {
    /// Up to `k` files most like `file`, best first, with their scores.
    /// Only files `allow` admits are considered, so what it rejects never
    /// shows up, not even as a gap. Only files with a score above 0 are
    /// returned.
    fn more_like_this(
        &self,
        file: FileId,
        allow: &dyn Fn(&str) -> bool,
        k: usize,
    ) -> Vec<(FileId, f32)>;
}

/// The content-based ranker: metadata cosines blended with mediasig's
/// family cosines, for files of the same kind.
pub struct ContentRanker<'a> {
    pub corpus: &'a Corpus,
    /// The query's kind's signatures, if the store has any.
    pub signatures: Option<&'a SignatureSet>,
    pub ids: &'a dyn ContentIds,
    pub weights: &'a Weights,
}

/// What a More like this query compares candidates against.
struct Query<'r> {
    file: FileId,
    /// Metadata cosines with every file sharing a feature.
    meta: HashMap<FileId, f32>,
    /// Whether the query has a metadata vector at all.
    has_meta: bool,
    /// Every row's mediasig scores, if the query has a signature.
    sigs: Option<(&'r SignatureSet, Vec<mediasig::Scores>)>,
}

impl<'a> ContentRanker<'a> {
    fn content_id(&self, id: FileId) -> Option<MediaId> {
        self.ids.id_of(self.corpus.rel(id)?, self.corpus.stamp(id))
    }

    fn query(&self, file: FileId, id: Option<MediaId>) -> Query<'a> {
        let vectors = &self.corpus.vectors;
        let sigs = (|| {
            let set = self.signatures?;
            let row = *set.row_of.get(&id?)?;
            let sig = set.index.signatures().get(row as usize)?;
            let q = set.index.query(sig);
            Some((set, set.index.scores(&q).collect()))
        })();
        Query {
            file,
            meta: vectors.similar(file),
            has_meta: vectors.has_vector(file),
            sigs,
        }
    }

    /// The candidate's similarity to the query in each family.
    fn scores(&self, q: &Query<'_>, c: FileId) -> Scores {
        let vectors = &self.corpus.vectors;
        let metadata =
            (q.has_meta && vectors.has_vector(c)).then(|| q.meta.get(&c).copied().unwrap_or(0.0));
        let signatures = q
            .sigs
            .as_ref()
            .and_then(|(set, scores)| {
                let row = *set.row_of.get(&self.content_id(c)?)?;
                scores.get(row as usize).copied()
            })
            .unwrap_or_default();
        Scores {
            metadata,
            signatures,
        }
    }

    /// Why each of `candidates` scores what it does against `file`
    /// (`REC_DEBUG`); `None` for a candidate with no family in common.
    pub fn explain(&self, file: FileId, candidates: &[FileId]) -> Vec<Option<Why>> {
        let q = self.query(file, self.content_id(file));
        candidates
            .iter()
            .map(|&c| {
                let families = self.scores(&q, c);
                let score = families.blend(self.weights)?;
                let shared = self.corpus.vectors.strongest_shared(q.file, c);
                Some(Why::new(score, families, 1.0, shared, self.weights))
            })
            .collect()
    }
}

impl Ranker for ContentRanker<'_> {
    fn more_like_this(
        &self,
        file: FileId,
        allow: &dyn Fn(&str) -> bool,
        k: usize,
    ) -> Vec<(FileId, f32)> {
        let vectors = &self.corpus.vectors;
        let Some(kind) = vectors.kind(file) else {
            return Vec::new();
        };
        let query_id = self.content_id(file);
        // Other copies of the same content are not recommendations.
        let same: HashSet<String> = query_id
            .map(|id| self.ids.rels_of(id).into_iter().collect())
            .unwrap_or_default();
        let q = self.query(file, query_id);

        let mut out: Vec<(FileId, f32)> = vectors
            .files_of(kind)
            .filter(|&c| c != file)
            .filter_map(|c| {
                let rel = self.corpus.rel(c)?;
                if same.contains(&**rel) || !allow(rel) {
                    return None;
                }
                let score = self.scores(&q, c).blend(self.weights)?;
                (score > 0.0).then_some((c, score))
            })
            .collect();
        // Best first; ties by path so the order never flickers.
        out.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| self.corpus.rel(a.0).cmp(&self.corpus.rel(b.0)))
        });
        out.truncate(k);
        out
    }
}
