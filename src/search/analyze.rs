//! How text becomes terms, shared by indexing, querying and highlighting so
//! that all three agree.

use crate::text::{FilenameTokenizer, Token, Tokenizer, WordTokenizer};

use super::doc::Field;

/// [`WordTokenizer`] after splitting at the same separators as
/// [`FilenameTokenizer`], but without its stoplist.
///
/// UAX #29 keeps `jane_doe` and `jane.doe` as one word while file names are
/// split into `jane` and `doe`. Running every field and the query through
/// the same split means a query word always lines up with the indexed
/// tokens, whichever field they came from.
#[derive(Clone, Copy, Debug, Default)]
pub struct SplitTokenizer {
    words: WordTokenizer,
}

/// The separator rule of [`FilenameTokenizer`]: ASCII whitespace and ASCII
/// punctuation other than the apostrophe. Each separator is one byte.
pub fn is_separator(c: char) -> bool {
    c.is_ascii_whitespace() || (c.is_ascii_punctuation() && c != '\'')
}

impl Tokenizer for SplitTokenizer {
    fn tokens<'a>(&self, text: &'a str) -> impl Iterator<Item = Token<'a>> {
        let mut out = Vec::new();
        let mut offset = 0;
        for piece in text.split(is_separator) {
            let start = offset;
            offset += piece.len() + 1;
            out.extend(self.words.tokens(piece).map(|t| Token {
                text: t.text,
                span: t.span.start + start..t.span.end + start,
            }));
        }
        out.into_iter()
    }
}

/// Tokens of one field's text: file names drop release noise, everything
/// else keeps every word.
pub fn field_tokens(field: Field, text: &str) -> Vec<Token<'_>> {
    match field {
        Field::Filename => FilenameTokenizer::new().tokens(text).collect(),
        _ => SplitTokenizer::default().tokens(text).collect(),
    }
}

/// Folds a facet label into its key with the same rules as search terms:
/// folded tokens joined by single spaces (`Jane  DOE` and `jane doe` are one
/// performer).
pub fn facet_key(label: &str) -> String {
    let mut key = String::new();
    for t in SplitTokenizer::default().tokens(label) {
        if !key.is_empty() {
            key.push(' ');
        }
        key.push_str(&t.text);
    }
    key
}

/// A release date's period as inclusive `YYYYMMDD` bounds. Partial dates
/// cover their whole year or month; a month end of `31` is fine because only
/// comparisons are made. Anything `valid_date` rejects is undated.
pub fn date_period(s: &str) -> Option<(u32, u32)> {
    let s = s.trim();
    if !crate::meta::model::valid_date(s) {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<u32>().ok();
    let year = num(0..4)?;
    match (num(5..7), num(8..10)) {
        (None, _) => Some((year * 10000 + 101, year * 10000 + 1231)),
        (Some(m), None) => Some((year * 10000 + m * 100 + 1, year * 10000 + m * 100 + 31)),
        (Some(m), Some(d)) => {
            let v = year * 10000 + m * 100 + d;
            Some((v, v))
        }
    }
}

/// Cuts `s` to at most `max` characters, on a char boundary.
pub fn truncate_chars(s: &str, max: usize) -> &str {
    s.char_indices().nth(max).map_or(s, |(i, _)| &s[..i])
}

/// Whether fuzzy matching may touch this term: never numbers (a typo in
/// `2024` must not find `2023`) or release noise.
pub fn fuzzy_allowed(term: &str) -> bool {
    !term.chars().all(|c| c.is_numeric()) && !FilenameTokenizer::is_stop(term)
}

/// Elasticsearch `AUTO` edit distance, in characters of folded text.
pub fn auto_distance(term: &str) -> u8 {
    match term.chars().count() {
        0..=2 => 0,
        3..=5 => 1,
        _ => 2,
    }
}

/// Extra terms for a token with apostrophes: UAX #29 keeps `d'été` and
/// `don't` whole, so the pieces are indexed too (`ete`, `don`) and a search
/// for the bare word finds them. Single letters are left out.
pub fn elision_pieces(token: &str) -> impl Iterator<Item = &str> {
    let split = token.contains(['\'', '\u{2019}']);
    token
        .split(['\'', '\u{2019}'])
        .filter(move |p| split && p.chars().nth(1).is_some())
}
