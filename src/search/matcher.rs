//! Expanding one query term into dictionary terms.

use std::sync::LazyLock;

use fst::{Automaton, automaton::Str};
use levenshtein_automata::{Distance, LevenshteinAutomatonBuilder};

use super::dict::{TermDict, TermId};

/// How well a dictionary term matches the query term, in `(0, 1]`.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub struct Quality(pub f32);

impl Quality {
    pub const EXACT: Quality = Quality(1.0);
    pub const PREFIX: Quality = Quality(0.8);
    pub const ONE_EDIT: Quality = Quality(0.6);
    pub const TWO_EDITS: Quality = Quality(0.4);

    fn edits(d: u8) -> Option<Quality> {
        match d {
            0 => Some(Quality::EXACT),
            1 => Some(Quality::ONE_EDIT),
            2 => Some(Quality::TWO_EDITS),
            _ => None,
        }
    }
}

/// Most dictionary terms one prefix or fuzzy matcher may expand to.
pub const MAX_EXPANSIONS: usize = 512;

pub trait TermMatcher {
    fn matches<'i>(
        &self,
        dict: &'i TermDict,
        term: &str,
    ) -> impl Iterator<Item = (TermId, Quality)> + 'i;
}

/// The term itself.
#[derive(Clone, Copy, Debug)]
pub struct Exact;

impl TermMatcher for Exact {
    fn matches<'i>(
        &self,
        dict: &'i TermDict,
        term: &str,
    ) -> impl Iterator<Item = (TermId, Quality)> + 'i {
        dict.get(term).map(|id| (id, Quality::EXACT)).into_iter()
    }
}

/// Terms that start with the query term (the word being typed).
#[derive(Clone, Copy, Debug)]
pub struct Prefix;

impl TermMatcher for Prefix {
    fn matches<'i>(
        &self,
        dict: &'i TermDict,
        term: &str,
    ) -> impl Iterator<Item = (TermId, Quality)> + 'i {
        let aut = Str::new(term).starts_with();
        let mut out = Vec::new();
        dict.search(&aut, MAX_EXPANSIONS, |key, id| {
            let q = if key == term.as_bytes() {
                Quality::EXACT
            } else {
                Quality::PREFIX
            };
            out.push((id, q));
        });
        out.into_iter()
    }
}

/// Terms within `distance` edits (a transposition costs 1). With `prefix`,
/// terms that start with something within that distance, for the word being
/// typed. Distances count characters: the automata run over UTF-8.
#[derive(Clone, Copy, Debug)]
pub struct Fuzzy {
    pub distance: u8,
    pub prefix: bool,
}

static BUILDERS: LazyLock<[LevenshteinAutomatonBuilder; 2]> = LazyLock::new(|| {
    [
        LevenshteinAutomatonBuilder::new(1, true),
        LevenshteinAutomatonBuilder::new(2, true),
    ]
});

impl TermMatcher for Fuzzy {
    fn matches<'i>(
        &self,
        dict: &'i TermDict,
        term: &str,
    ) -> impl Iterator<Item = (TermId, Quality)> + 'i {
        let mut out = Vec::new();
        let builder = match self.distance {
            1 => Some(&BUILDERS[0]),
            2 => Some(&BUILDERS[1]),
            _ => None,
        };
        if let Some(builder) = builder {
            let dfa = if self.prefix {
                builder.build_prefix_dfa(term)
            } else {
                builder.build_dfa(term)
            };
            let prefix = self.prefix;
            dict.search(&dfa, MAX_EXPANSIONS, |key, id| {
                let Distance::Exact(d) = dfa.eval(key) else {
                    return;
                };
                if let Some(q) = Quality::edits(d) {
                    // A prefix match is never worth more than a plain prefix.
                    let q = if prefix && key != term.as_bytes() {
                        Quality(q.0.min(Quality::PREFIX.0))
                    } else {
                        q
                    };
                    out.push((id, q));
                }
            });
        }
        out.into_iter()
    }
}
