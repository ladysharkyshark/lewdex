//! The term dictionary: an immutable fst built at the last merge plus a
//! small mutable delta for terms seen since. Lookups and automaton searches
//! check both.

use std::collections::BTreeMap;

use fst::{Automaton, IntoStreamer, Map, Streamer};

/// Index of a term's postings list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TermId(pub u32);

impl TermId {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

#[derive(Default)]
pub struct TermDict {
    main: Map<Vec<u8>>,
    delta: BTreeMap<Box<str>, TermId>,
}

impl std::fmt::Debug for TermDict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TermDict")
            .field("main", &self.main.len())
            .field("delta", &self.delta.len())
            .finish()
    }
}

impl TermDict {
    /// Builds a dictionary whose fst holds every given term. `terms` must be
    /// sorted by bytes and free of duplicates, as a merge produces them.
    pub fn from_sorted<'a>(terms: impl IntoIterator<Item = (&'a str, TermId)>) -> Self {
        let main = Map::from_iter(terms.into_iter().map(|(t, id)| (t, u64::from(id.0))))
            .expect("merge yields sorted, unique terms");
        Self {
            main,
            delta: BTreeMap::new(),
        }
    }

    pub fn get(&self, term: &str) -> Option<TermId> {
        self.main
            .get(term)
            .and_then(|v| u32::try_from(v).ok())
            .map(TermId)
            .or_else(|| self.delta.get(term).copied())
    }

    /// Adds a new term to the delta. The caller checks [`TermDict::get`] first.
    pub fn insert(&mut self, term: &str, id: TermId) {
        self.delta.insert(term.into(), id);
    }

    pub fn delta_len(&self) -> usize {
        self.delta.len()
    }

    /// Calls `f` for every term the automaton accepts, at most `limit`
    /// times, main fst first. Dead automaton states prune whole branches of
    /// the fst; the delta is small and checked term by term.
    pub fn search<A: Automaton>(&self, aut: &A, limit: usize, mut f: impl FnMut(&[u8], TermId)) {
        let mut seen = 0;
        let mut stream = self.main.search(aut).into_stream();
        while let Some((term, v)) = stream.next() {
            if seen == limit {
                return;
            }
            if let Ok(v) = u32::try_from(v) {
                f(term, TermId(v));
                seen += 1;
            }
        }
        for (term, &id) in &self.delta {
            if seen == limit {
                return;
            }
            if accepts(aut, term.as_bytes()) {
                f(term.as_bytes(), id);
                seen += 1;
            }
        }
    }
}

fn accepts<A: Automaton>(aut: &A, bytes: &[u8]) -> bool {
    let mut state = aut.start();
    for &b in bytes {
        if !aut.can_match(&state) {
            return false;
        }
        state = aut.accept(&state, b);
    }
    aut.is_match(&state)
}
