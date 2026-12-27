//! The inverted index: folded terms to `(id, field mask)` postings, facet
//! value sets, and per-file filter data. It holds ids, never file text;
//! anything that needs text reads it from a [`RecordSource`].

use std::{
    cell::RefCell,
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::Range,
    time::Duration,
};

use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{AtomKind, CaseMatching, Normalization, Pattern},
};

use crate::{
    index::{Cursor, Direction, Position, SortBy},
    library::Kind,
};

use super::{
    analyze::{auto_distance, date_period, elision_pieces, facet_key, field_tokens, fuzzy_allowed},
    dict::{TermDict, TermId},
    doc::{DocId, Field, FieldMask, RecordSource, SearchDoc},
    matcher::{Exact, Fuzzy, Prefix, Quality, TermMatcher},
    query::{Query, QueryTerm},
    score::{Bm25fLite, Hit, Scorer, idf},
    sort::{self, KeyParts},
};

/// Merge the delta into a new fst once it holds this many terms.
pub const MERGE_THRESHOLD: usize = 4096;
/// How many of the best token hits nucleo re-scores for its bonus.
pub const BONUS_POOL: usize = 500;
/// The most the nucleo bonus adds, relative to the best token score.
const BONUS_SHARE: f32 = 0.25;

/// Facets the panel filters and counts by.
/// Its URL parameter is the lowercase name; its label is the message.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    strum::EnumString,
    strum::IntoStaticStr,
    strum::EnumMessage,
)]
#[strum(serialize_all = "lowercase")]
pub enum Facet {
    #[strum(message = "Tags")]
    Tag,
    #[strum(message = "Performers")]
    Performer,
    #[strum(message = "Studios")]
    Studio,
    #[strum(message = "Collections")]
    Collection,
}

impl Facet {
    pub const ALL: [Facet; 4] = [
        Facet::Tag,
        Facet::Performer,
        Facet::Studio,
        Facet::Collection,
    ];

    /// The URL parameter.
    pub fn param(self) -> &'static str {
        self.into()
    }

    pub fn label(self) -> &'static str {
        strum::EnumMessage::get_message(&self).unwrap_or_default()
    }

    fn slot(self) -> usize {
        match self {
            Facet::Tag => 0,
            Facet::Performer => 1,
            Facet::Studio => 2,
            Facet::Collection => 3,
        }
    }

    fn values<'s, 'd>(self, doc: &'s SearchDoc<'d>) -> &'s [&'d str] {
        match self {
            Facet::Tag => &doc.tags,
            Facet::Performer => &doc.performers,
            Facet::Studio => &doc.studios,
            Facet::Collection => &doc.collections,
        }
    }
}

/// The panel's filters. All of them must hold (AND), including every
/// picked facet value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filters {
    pub kind: Option<Kind>,
    /// Inclusive `YYYYMMDD` lower bound (start of the typed period).
    pub from: Option<u32>,
    /// Inclusive `YYYYMMDD` upper bound (end of the typed period).
    pub to: Option<u32>,
    /// Facet values as shown; matched after folding.
    pub facets: Vec<(Facet, String)>,
    /// Inclusive. A file whose duration isn't known never matches, nor does
    /// one of unknown dimensions while `min_height` is set.
    pub min_duration: Option<Duration>,
    pub max_duration: Option<Duration>,
    /// In pixels, compared with the shorter side: a portrait 1080x1920 video
    /// is a 1080p one too.
    pub min_height: Option<u32>,
    /// Added then or later, in [`SearchDoc::added`]'s unit.
    pub added_since: Option<i64>,
    /// The sections the searcher may see; `None` for all. Not a filter the
    /// panel sets, so it doesn't count for [`Filters::is_empty`]: it only
    /// narrows what the others find.
    pub sections: Option<Vec<String>>,
}

impl Filters {
    /// Sets the date range from typed dates; invalid ones are ignored.
    pub fn with_dates(mut self, from: Option<&str>, to: Option<&str>) -> Self {
        self.from = from.and_then(date_period).map(|p| p.0);
        self.to = to.and_then(date_period).map(|p| p.1);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.kind.is_none()
            && self.from.is_none()
            && self.to.is_none()
            && self.facets.is_empty()
            && self.min_duration.is_none()
            && self.max_duration.is_none()
            && self.min_height.is_none()
            && self.added_since.is_none()
    }

    /// Whether a file in `section` may be shown.
    fn section_ok(&self, section: &str) -> bool {
        self.sections
            .as_ref()
            .is_none_or(|s| s.iter().any(|v| v == section))
    }

    fn dates_set(&self) -> bool {
        self.from.is_some() || self.to.is_some()
    }

    /// A file's release period overlaps the range; undated files never
    /// match while a date filter is set.
    fn date_ok(&self, period: Option<(u32, u32)>) -> bool {
        if !self.dates_set() {
            return true;
        }
        period.is_some_and(|(start, end)| {
            self.from.is_none_or(|f| end >= f) && self.to.is_none_or(|t| start <= t)
        })
    }
}

/// One search: what to match, in which order, from where.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    pub query: &'a Query,
    pub filters: &'a Filters,
    pub sort: SortBy,
    pub dir: Direction,
    pub after: Option<&'a Cursor>,
    pub limit: usize,
}

#[derive(Debug)]
pub struct Page<Id> {
    /// Matches in total, across all pages.
    pub total: usize,
    pub items: Vec<(Id, f32)>,
    /// Present when more results follow.
    pub next: Option<Cursor>,
    pub highlighter: Highlighter,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FacetCount {
    pub value: String,
    pub count: usize,
}

#[derive(Clone, Debug)]
struct DocEntry {
    terms: Vec<TermId>,
    kind: Kind,
    section: Box<str>,
    date: Option<(u32, u32)>,
    duration: Option<Duration>,
    shape: Option<(u32, u32)>,
    added: i64,
    facets: Vec<(Facet, Box<str>)>,
}

#[derive(Clone, Debug)]
struct FacetValue<Id> {
    label: Box<str>,
    ids: BTreeSet<Id>,
}

pub struct SearchIndex<Id: DocId, S: Scorer = Bm25fLite> {
    dict: TermDict,
    /// `TermId` to its text, for merges and highlighting.
    terms: Vec<Box<str>>,
    /// `TermId` to postings sorted by id. Emptied lists stay until a merge.
    postings: Vec<Vec<(Id, FieldMask)>>,
    docs: HashMap<Id, DocEntry>,
    facets: [HashMap<Box<str>, FacetValue<Id>>; 4],
    scorer: S,
    merges: u64,
}

impl<Id: DocId> Default for SearchIndex<Id> {
    fn default() -> Self {
        Self::with_scorer(Bm25fLite)
    }
}

impl<Id: DocId, S: Scorer> std::fmt::Debug for SearchIndex<Id, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchIndex")
            .field("dict", &self.dict)
            .field("docs", &self.docs.len())
            .field("merges", &self.merges)
            .finish_non_exhaustive()
    }
}

impl<Id: DocId, S: Scorer> SearchIndex<Id, S> {
    pub fn with_scorer(scorer: S) -> Self {
        Self {
            dict: TermDict::default(),
            terms: Vec::new(),
            postings: Vec::new(),
            docs: HashMap::new(),
            facets: Default::default(),
            scorer,
            merges: 0,
        }
    }

    /// Merges done so far, for the status panel.
    pub fn merges(&self) -> u64 {
        self.merges
    }

    pub fn delta_len(&self) -> usize {
        self.dict.delta_len()
    }

    /// Indexes a file, replacing what was indexed for `id` before.
    pub fn upsert(&mut self, id: Id, doc: &SearchDoc<'_>) {
        self.remove(id);
        let mut fields: BTreeMap<String, FieldMask> = BTreeMap::new();
        for (field, text) in doc.texts() {
            for t in field_tokens(field, text) {
                for piece in elision_pieces(&t.text) {
                    *fields.entry(piece.to_owned()).or_default() |= field.bit();
                }
                *fields.entry(t.text.into_owned()).or_default() |= field.bit();
            }
        }
        let mut terms = Vec::with_capacity(fields.len());
        for (text, mask) in fields {
            let tid = self.term_id(&text);
            let list = &mut self.postings[tid.index()];
            match list.binary_search_by(|p| p.0.cmp(&id)) {
                Ok(i) => list[i].1 = mask,
                Err(i) => list.insert(i, (id, mask)),
            }
            terms.push(tid);
        }
        let mut facets: Vec<(Facet, Box<str>)> = Vec::new();
        for facet in Facet::ALL {
            for &label in facet.values(doc) {
                let key = facet_key(label);
                if key.is_empty()
                    || facets
                        .iter()
                        .any(|(f, k)| *f == facet && **k == *key.as_str())
                {
                    continue;
                }
                self.facets[facet.slot()]
                    .entry(key.as_str().into())
                    .or_insert_with(|| FacetValue {
                        label: label.trim().into(),
                        ids: BTreeSet::new(),
                    })
                    .ids
                    .insert(id);
                facets.push((facet, key.into_boxed_str()));
            }
        }
        self.docs.insert(
            id,
            DocEntry {
                terms,
                kind: doc.kind,
                section: doc.section.into(),
                date: doc.date.and_then(date_period),
                duration: doc.duration,
                shape: doc.shape,
                added: doc.added,
                facets,
            },
        );
        if self.dict.delta_len() >= MERGE_THRESHOLD {
            self.merge();
        }
    }

    /// Forgets a file. Its id may be reused as soon as this returns.
    pub fn remove(&mut self, id: Id) {
        let Some(entry) = self.docs.remove(&id) else {
            return;
        };
        for tid in entry.terms {
            let list = &mut self.postings[tid.index()];
            if let Ok(i) = list.binary_search_by(|p| p.0.cmp(&id)) {
                list.remove(i);
            }
        }
        for (facet, key) in entry.facets {
            let map = &mut self.facets[facet.slot()];
            if let Some(v) = map.get_mut(&key) {
                v.ids.remove(&id);
                if v.ids.is_empty() {
                    map.remove(&key);
                }
            }
        }
    }

    fn term_id(&mut self, text: &str) -> TermId {
        if let Some(id) = self.dict.get(text) {
            return id;
        }
        let id = TermId(u32::try_from(self.terms.len()).expect("fewer than 2^32 terms"));
        self.terms.push(text.into());
        self.postings.push(Vec::new());
        self.dict.insert(text, id);
        id
    }

    /// Rebuilds the fst from every term that still has postings, empties
    /// the delta and drops dead terms. Call after a full rescan too.
    pub fn merge(&mut self) {
        let mut live: Vec<usize> = (0..self.terms.len())
            .filter(|&i| !self.postings[i].is_empty())
            .collect();
        live.sort_by(|&a, &b| self.terms[a].as_bytes().cmp(self.terms[b].as_bytes()));
        let mut remap = vec![None; self.terms.len()];
        let mut terms = Vec::with_capacity(live.len());
        let mut postings = Vec::with_capacity(live.len());
        for (new, &old) in live.iter().enumerate() {
            remap[old] = Some(TermId(u32::try_from(new).expect("fewer than 2^32 terms")));
            terms.push(std::mem::take(&mut self.terms[old]));
            postings.push(std::mem::take(&mut self.postings[old]));
        }
        for entry in self.docs.values_mut() {
            entry.terms = entry
                .terms
                .iter()
                .filter_map(|t| remap[t.index()])
                .collect();
        }
        self.dict = TermDict::from_sorted(
            terms
                .iter()
                .enumerate()
                .map(|(i, t)| (&**t, TermId(u32::try_from(i).unwrap_or(u32::MAX)))),
        );
        self.terms = terms;
        self.postings = postings;
        self.merges += 1;
    }

    /// Every dictionary term a query term expands to, with the best quality.
    fn expand(&self, term: &QueryTerm) -> Vec<(TermId, Quality)> {
        let mut best: HashMap<TermId, Quality> = HashMap::new();
        let mut add = |it: &mut dyn Iterator<Item = (TermId, Quality)>| {
            for (id, q) in it {
                let slot = best.entry(id).or_insert(q);
                if q > *slot {
                    *slot = q;
                }
            }
        };
        add(&mut Exact.matches(&self.dict, &term.text));
        if !term.exact {
            if term.prefix {
                add(&mut Prefix.matches(&self.dict, &term.text));
            }
            let distance = auto_distance(&term.text);
            if distance > 0 && fuzzy_allowed(&term.text) {
                let fuzzy = Fuzzy {
                    distance,
                    prefix: term.prefix,
                };
                add(&mut fuzzy.matches(&self.dict, &term.text));
            }
        }
        let mut out: Vec<_> = best
            .into_iter()
            .filter(|(id, _)| !self.postings[id.index()].is_empty())
            .collect();
        out.sort_by_key(|(id, _)| *id);
        out
    }

    /// Ids allowed by the facet filters, smallest set first; `None` when no
    /// facet is picked.
    fn facet_allowed(&self, filters: &Filters) -> Option<HashSet<Id>> {
        let mut sets: Vec<&BTreeSet<Id>> = Vec::new();
        for (facet, value) in &filters.facets {
            match self.facets[facet.slot()].get(facet_key(value).as_str()) {
                Some(v) => sets.push(&v.ids),
                None => return Some(HashSet::new()),
            }
        }
        sets.sort_by_key(|s| s.len());
        let (first, rest) = sets.split_first()?;
        Some(
            first
                .iter()
                .copied()
                .filter(|id| rest.iter().all(|s| s.contains(id)))
                .collect(),
        )
    }

    /// The fields of `id` that contain every word of `phrase` (none when a
    /// word isn't indexed for it).
    fn phrase_fields(&self, phrase: &[String], id: Id) -> FieldMask {
        let mut mask = FieldMask(u8::MAX);
        for word in phrase {
            let Some(tid) = self.dict.get(word) else {
                return FieldMask::default();
            };
            let list = &self.postings[tid.index()];
            match list.binary_search_by(|p| p.0.cmp(&id)) {
                Ok(i) => mask.0 &= list[i].1.0,
                Err(_) => return FieldMask::default(),
            }
        }
        mask
    }

    /// Every match with its relevance score, unordered.
    fn matching<R: RecordSource<Id = Id>>(
        &self,
        source: &R,
        query: &Query,
        filters: &Filters,
    ) -> (Vec<(Id, f32)>, Highlighter) {
        let mut hl = Highlighter::default();
        if query.is_empty() && filters.is_empty() {
            return (Vec::new(), hl);
        }
        let allowed = self.facet_allowed(filters);
        let passes = |id: &Id| -> bool {
            allowed.as_ref().is_none_or(|a| a.contains(id))
                && self.docs.get(id).is_some_and(|e| {
                    filters.kind.is_none_or(|k| e.kind == k)
                        && filters.date_ok(e.date)
                        && filters
                            .min_duration
                            .is_none_or(|min| e.duration.is_some_and(|d| d >= min))
                        && filters
                            .max_duration
                            .is_none_or(|max| e.duration.is_some_and(|d| d <= max))
                        && filters
                            .min_height
                            .is_none_or(|min| e.shape.is_some_and(|(w, h)| w.min(h) >= min))
                        && filters.added_since.is_none_or(|t| e.added >= t)
                        && filters.section_ok(&e.section)
                })
        };

        // AND across terms, OR across each term's expansions, rarest first.
        let n = self.docs.len();
        let mut expanded: Vec<Vec<(TermId, Quality)>> =
            query.terms.iter().map(|t| self.expand(t)).collect();
        expanded.sort_by_key(|e| {
            e.iter()
                .map(|(t, _)| self.postings[t.index()].len())
                .sum::<usize>()
        });
        let mut scores: Option<HashMap<Id, f32>> = None;
        for exps in &expanded {
            // One idf per query term, from every file any of its expansions
            // occurs in, so a rare prefix or typo match can't outscore the
            // exact word: quality alone orders the expansions.
            let df = if exps.len() == 1 {
                exps.first()
                    .map_or(0, |(t, _)| self.postings[t.index()].len())
            } else {
                exps.iter()
                    .flat_map(|(t, _)| self.postings[t.index()].iter().map(|p| p.0))
                    .collect::<HashSet<Id>>()
                    .len()
            };
            let idf = idf(n, df);
            let mut term_scores: HashMap<Id, f32> = HashMap::new();
            for &(tid, quality) in exps {
                let list = &self.postings[tid.index()];
                let text = &self.terms[tid.index()];
                hl.terms.insert(text.to_string());
                for &(id, fields) in list {
                    if scores.as_ref().is_some_and(|s| !s.contains_key(&id)) || !passes(&id) {
                        continue;
                    }
                    let s = self.scorer.score(&Hit {
                        idf,
                        fields,
                        quality,
                    });
                    let slot = term_scores.entry(id).or_insert(s);
                    *slot = slot.max(s);
                }
            }
            scores = Some(match scores {
                None => term_scores,
                Some(mut prev) => {
                    prev.retain(|id, _| term_scores.contains_key(id));
                    for (id, s) in &mut prev {
                        *s += term_scores[id];
                    }
                    prev
                }
            });
            if scores.as_ref().is_some_and(HashMap::is_empty) {
                break;
            }
        }
        let positive = !query.terms.is_empty();
        let mut hits: HashMap<Id, f32> = match scores {
            Some(s) => s,
            None => self
                .docs
                .keys()
                .copied()
                .filter(|id| passes(id))
                .map(|id| (id, 0.0))
                .collect(),
        };

        let excluded: HashSet<Id> = query
            .excluded
            .iter()
            .filter_map(|w| self.dict.get(w))
            .flat_map(|t| self.postings[t.index()].iter().map(|p| p.0))
            .collect();
        // Only fields that hold every word of a phrase can hold the phrase,
        // and the postings say which those are: most candidates are settled
        // without building the document, and the rest only tokenise those
        // fields.
        let phrase_ok = |id: Id| -> bool {
            if query.phrases.is_empty() && query.excluded_phrases.is_empty() {
                return true;
            }
            let mut doc = None;
            let mut holds = |phrase: &[String]| -> bool {
                let fields = self.phrase_fields(phrase, id);
                if fields.0 == 0 {
                    return false;
                }
                let doc = doc.get_or_insert_with(|| source.doc(id));
                doc.as_ref().is_some_and(|d| has_phrase(d, phrase, fields))
            };
            query.phrases.iter().all(|p| holds(p))
                && !query.excluded_phrases.iter().any(|p| holds(p))
        };
        hits.retain(|id, _| !excluded.contains(id) && phrase_ok(*id));

        let mut out: Vec<(Id, f32)> = hits.into_iter().collect();
        let pattern = (!query.fuzzy_text.is_empty()).then(|| {
            Pattern::new(
                &query.fuzzy_text,
                CaseMatching::Smart,
                Normalization::Smart,
                AtomKind::Fuzzy,
            )
        });
        if let Some(pattern) = pattern {
            let mut matcher = Matcher::new(Config::DEFAULT);
            if out.is_empty() && positive {
                // Fallback: nothing matched as words, so let nucleo look at
                // the short fields of everything the filters allow.
                out = self
                    .docs
                    .keys()
                    .copied()
                    .filter(|id| passes(id) && !excluded.contains(id))
                    .filter_map(|id| {
                        let s = nucleo_score(&pattern, &mut matcher, &source.doc(id)?)?;
                        Some((id, s as f32))
                    })
                    .filter(|&(id, _)| phrase_ok(id))
                    .collect();
                // nucleo's raw scores are on their own scale; keep (0, 1].
                let max = out.iter().map(|h| h.1).fold(0.0, f32::max);
                if max > 0.0 {
                    for h in &mut out {
                        h.1 /= max;
                    }
                }
                hl.pattern = Some(pattern);
            } else if positive {
                // Bonus for abbreviation-style matches among the best hits.
                out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                let pool = out.len().min(BONUS_POOL);
                let top = out.first().map_or(0.0, |h| h.1);
                let bonus: Vec<Option<u32>> = out[..pool]
                    .iter()
                    .map(|(id, _)| nucleo_score(&pattern, &mut matcher, &source.doc(*id)?))
                    .collect();
                let max = bonus.iter().flatten().copied().max().unwrap_or(0);
                if max > 0 {
                    for ((_, s), b) in out.iter_mut().zip(bonus) {
                        *s += BONUS_SHARE * top * b.unwrap_or(0) as f32 / max as f32;
                    }
                }
            }
        }
        (out, hl)
    }

    /// Runs a search and returns one page of it.
    ///
    /// Every match gets its sort key, but only the page itself is sorted:
    /// matches at or before the cursor are dropped first, then the `limit`
    /// smallest of the rest are selected (linear) and sorted.
    pub fn search<R: RecordSource<Id = Id>>(&self, source: &R, req: &Request<'_>) -> Page<Id> {
        let (matches, highlighter) = self.matching(source, req.query, req.filters);
        let order = sort::order(req.sort, req.dir);
        let after = req.after.filter(|c| c.order == order).map(|c| &c.position);
        let mut total = 0;
        let mut keyed: Vec<(Position, Id, f32)> = matches
            .into_iter()
            .filter_map(|(id, score)| {
                let f = source.sort_fields(id)?;
                let parts = KeyParts {
                    score,
                    name_key: f.name_key,
                    filename_key: f.filename_key,
                    added: f.added,
                    size: f.size,
                    duration: f.duration,
                    released: self.docs.get(&id).and_then(|e| e.date).map(|d| d.0),
                    id: id.file_id(),
                };
                total += 1;
                let position = sort::position(req.sort, req.dir, &parts);
                after
                    .is_none_or(|c| sort::COMPARE.cmp(&position, c) == Ordering::Greater)
                    .then_some((position, id, score))
            })
            .collect();
        let cmp = |a: &(Position, Id, f32), b: &(Position, Id, f32)| sort::COMPARE.cmp(&a.0, &b.0);
        let more = keyed.len() > req.limit;
        if more {
            keyed.select_nth_unstable_by(req.limit, cmp);
            keyed.truncate(req.limit);
        }
        keyed.sort_unstable_by(cmp);
        let next = keyed.last().filter(|_| more).map(|last| Cursor {
            order,
            position: last.0.clone(),
        });
        let items = keyed
            .into_iter()
            .map(|(_, id, score)| (id, score))
            .collect();
        Page {
            total,
            items,
            next,
            highlighter,
        }
    }

    /// Every value of one facet in the library (in the `sections` given,
    /// `None` for all), most common first (ties alphabetical), for clients
    /// that match on their own.
    pub fn facet_values(&self, facet: Facet, sections: Option<&[String]>) -> Vec<FacetCount> {
        let visible = |id: &Id| {
            sections.is_none_or(|s| {
                self.docs
                    .get(id)
                    .is_some_and(|e| s.iter().any(|v| **v == *e.section))
            })
        };
        let mut out: Vec<FacetCount> = self.facets[facet.slot()]
            .values()
            .map(|v| FacetCount {
                value: v.label.to_string(),
                count: v.ids.iter().filter(|id| visible(id)).count(),
            })
            .filter(|c| c.count > 0)
            .collect();
        out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value)));
        out
    }

    /// Values of one facet among the files the query and filters match (all
    /// files when both are empty), most common first. `prefix` narrows to
    /// values with a word starting with it.
    pub fn facet_counts<R: RecordSource<Id = Id>>(
        &self,
        source: &R,
        facet: Facet,
        query: &Query,
        filters: &Filters,
        prefix: &str,
        limit: usize,
    ) -> Vec<FacetCount> {
        let prefix = facet_key(prefix);
        let wanted = |key: &str| {
            prefix.is_empty()
                || key.starts_with(&prefix)
                || key
                    .match_indices(' ')
                    .any(|(i, _)| key[i + 1..].starts_with(&prefix))
        };
        let mut counts: HashMap<&str, usize> = HashMap::new();
        if query.is_empty() && filters.is_empty() {
            for (key, v) in &self.facets[facet.slot()] {
                if wanted(key) {
                    let n = v
                        .ids
                        .iter()
                        .filter(|id| {
                            self.docs
                                .get(id)
                                .is_some_and(|e| filters.section_ok(&e.section))
                        })
                        .count();
                    if n > 0 {
                        counts.insert(key, n);
                    }
                }
            }
        } else {
            for (id, _) in self.matching(source, query, filters).0 {
                let Some(e) = self.docs.get(&id) else {
                    continue;
                };
                for (f, key) in &e.facets {
                    if *f == facet && wanted(key) {
                        *counts.entry(key).or_default() += 1;
                    }
                }
            }
        }
        let map = &self.facets[facet.slot()];
        let mut out: Vec<FacetCount> = counts
            .into_iter()
            .filter_map(|(key, count)| {
                Some(FacetCount {
                    value: map.get(key)?.label.to_string(),
                    count,
                })
            })
            .collect();
        out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value)));
        out.truncate(limit);
        out
    }

    /// Live postings and facets, for comparing an index with a rebuild.
    #[cfg(test)]
    pub fn dump(&self) -> Dump {
        let terms = self
            .postings
            .iter()
            .enumerate()
            .filter(|(_, p)| !p.is_empty())
            .map(|(i, p)| {
                let t = self.terms[i].to_string();
                assert_eq!(
                    self.dict.get(&t).map(|d| d.index()),
                    Some(i),
                    "dict maps {t}"
                );
                (
                    t,
                    p.iter()
                        .map(|(id, m)| (u64::from(id.file_id().0), m.0))
                        .collect(),
                )
            })
            .collect();
        let facets = Facet::ALL
            .iter()
            .flat_map(|&f| {
                self.facets[f.slot()].iter().map(move |(k, v)| {
                    (
                        (f, k.to_string()),
                        v.ids.iter().map(|i| u64::from(i.file_id().0)).collect(),
                    )
                })
            })
            .collect();
        (terms, facets)
    }
}

/// Live postings by term, and facet members by value.
#[cfg(test)]
pub type Dump = (
    BTreeMap<String, Vec<(u64, u8)>>,
    BTreeMap<(Facet, String), Vec<u64>>,
);

/// The best nucleo score over a file's short fields.
fn nucleo_score(pattern: &Pattern, matcher: &mut Matcher, doc: &SearchDoc<'_>) -> Option<u32> {
    let mut buf = Vec::new();
    doc.texts()
        .filter(|(f, _)| f.is_short())
        .filter_map(|(_, text)| pattern.score(Utf32Str::new(text, &mut buf), matcher))
        .max()
}

/// Whether one of `fields` holds the folded words next to each other.
fn has_phrase(doc: &SearchDoc<'_>, phrase: &[String], fields: FieldMask) -> bool {
    doc.texts()
        .filter(|(f, _)| fields.contains(*f))
        .any(|(field, text)| {
            let tokens: Vec<_> = field_tokens(field, text);
            tokens
                .windows(phrase.len())
                .any(|w| w.iter().zip(phrase).all(|(t, p)| t.text == *p))
        })
}

/// Marks what matched in text shown on a result card.
#[derive(Default)]
pub struct Highlighter {
    /// Folded dictionary terms the query expanded to.
    terms: HashSet<String>,
    /// Set when results came from the nucleo fallback.
    pattern: Option<Pattern>,
    /// One matcher for every field highlighted (a matcher preallocates its
    /// scoring matrix), made on first use.
    matcher: RefCell<Option<Matcher>>,
}

impl std::fmt::Debug for Highlighter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Highlighter")
            .field("terms", &self.terms)
            .field("pattern", &self.pattern)
            .finish_non_exhaustive()
    }
}

impl Highlighter {
    /// Byte ranges of `text` to mark, sorted and non-overlapping.
    pub fn spans(&self, field: Field, text: &str) -> Vec<Range<usize>> {
        if let Some(pattern) = &self.pattern {
            // nucleo's indices count graphemes; only plain ASCII maps 1:1.
            if !text.is_ascii() {
                return Vec::new();
            }
            let mut matcher = self.matcher.borrow_mut();
            let matcher = matcher.get_or_insert_with(|| Matcher::new(Config::DEFAULT));
            let mut buf = Vec::new();
            let mut idx = Vec::new();
            if pattern
                .indices(Utf32Str::new(text, &mut buf), matcher, &mut idx)
                .is_none()
            {
                return Vec::new();
            }
            idx.sort_unstable();
            idx.dedup();
            let mut out: Vec<Range<usize>> = Vec::new();
            for i in idx {
                let i = i as usize;
                match out.last_mut() {
                    Some(r) if r.end == i => r.end = i + 1,
                    _ => out.push(i..i + 1),
                }
            }
            return out;
        }
        field_tokens(field, text)
            .into_iter()
            .filter(|t| {
                self.terms.contains(&*t.text)
                    || elision_pieces(&t.text).any(|p| self.terms.contains(p))
            })
            .map(|t| t.span)
            .collect()
    }
}
