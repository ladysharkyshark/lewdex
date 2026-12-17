//! The query box: plain words, `"quoted phrases"` and `-negation`. There is
//! no field syntax; filters come only from the panel.

use crate::text::Tokenizer;

use super::analyze::{SplitTokenizer, truncate_chars};

/// Longest query the server looks at, in characters. Longer input is cut
/// silently.
pub const MAX_QUERY_CHARS: usize = 256;

/// One required word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryTerm {
    /// Folded.
    pub text: String,
    /// The word still being typed: also match terms that start with it.
    pub prefix: bool,
    /// From a phrase: no prefix or typo matching.
    pub exact: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// The truncated input.
    pub raw: String,
    /// Every word that must match, phrase words included.
    pub terms: Vec<QueryTerm>,
    /// Folded word sequences that must appear next to each other in one field.
    pub phrases: Vec<Vec<String>>,
    /// Single words that must not occur.
    pub excluded: Vec<String>,
    /// Word sequences that must not occur.
    pub excluded_phrases: Vec<Vec<String>>,
    /// Unquoted, unnegated input for nucleo, which matches whole strings.
    pub fuzzy_text: String,
}

impl Query {
    pub fn parse(input: &str) -> Query {
        let raw = truncate_chars(input, MAX_QUERY_CHARS);
        let mut q = Query {
            raw: raw.to_owned(),
            ..Query::default()
        };
        let mut rest = raw;
        let mut last_bare: Option<usize> = None;
        loop {
            rest = rest.trim_start();
            if rest.is_empty() {
                break;
            }
            let negated = rest.len() > 1 && rest.starts_with('-');
            let body = if negated { &rest[1..] } else { rest };
            if let Some(inner) = body.strip_prefix('"') {
                // A phrase runs to the next quote, or to the end if unclosed.
                let (phrase, after) = inner.split_once('"').unwrap_or((inner, ""));
                let words = fold_words(phrase);
                if !words.is_empty() {
                    if negated {
                        q.excluded_phrases.push(words);
                    } else {
                        q.terms.extend(words.iter().map(|w| QueryTerm {
                            text: w.clone(),
                            prefix: false,
                            exact: true,
                        }));
                        q.phrases.push(words);
                    }
                }
                rest = after;
                last_bare = None;
                continue;
            }
            let end = body.find(char::is_whitespace).unwrap_or(body.len());
            let chunk = &body[..end];
            rest = &body[end..];
            let words = fold_words(chunk);
            if negated {
                match words.len() {
                    0 => {}
                    1 => q.excluded.extend(words),
                    _ => q.excluded_phrases.push(words),
                }
                last_bare = None;
            } else if !words.is_empty() {
                if !q.fuzzy_text.is_empty() {
                    q.fuzzy_text.push(' ');
                }
                q.fuzzy_text.push_str(chunk);
                q.terms.extend(words.into_iter().map(|w| QueryTerm {
                    text: w,
                    prefix: false,
                    exact: false,
                }));
                last_bare = Some(q.terms.len() - 1);
            }
        }
        // The last word is still being typed unless a space followed it.
        if let Some(i) = last_bare
            && !raw.ends_with(char::is_whitespace)
            && let Some(t) = q.terms.get_mut(i)
        {
            t.prefix = true;
        }
        q
    }

    /// Nothing that could select or exclude a file.
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty() && self.excluded.is_empty() && self.excluded_phrases.is_empty()
    }
}

fn fold_words(s: &str) -> Vec<String> {
    SplitTokenizer::default()
        .tokens(s)
        .map(|t| t.text.into_owned())
        .collect()
}
