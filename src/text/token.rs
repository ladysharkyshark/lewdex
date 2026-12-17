use std::{borrow::Cow, ops::Range};

use icu_segmenter::{WordSegmenter, WordSegmenterBorrowed, options::WordBreakInvariantOptions};

use super::TextFold;

/// One folded word and where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token<'a> {
    /// The word after [`TextFold`]; borrowed when folding changed nothing.
    pub text: Cow<'a, str>,
    /// Byte range of the unfolded word in the tokenized text, on char
    /// boundaries, for highlighting.
    pub span: Range<usize>,
}

/// Splits text into folded tokens.
///
/// Implementations yield tokens in text order with non-empty, non-overlapping
/// spans, and `TextFold.fold(&text[token.span]) == token.text` holds for every
/// token.
pub trait Tokenizer {
    fn tokens<'a>(&self, text: &'a str) -> impl Iterator<Item = Token<'a>>;
}

/// Words as found by the rule-based UAX #29 word segmenter.
///
/// Only word-like segments (letters, numbers, ideographs) become tokens;
/// spaces, punctuation and symbols are skipped. UAX #29 keeps some joined
/// forms as one word: `don't`, `3.14`, `jane_doe` and `jane.doe` are each a
/// single token. [`FilenameTokenizer`] splits those for file names.
///
/// This uses `WordSegmenter::new_for_non_complex_scripts`, so scripts written
/// without spaces (Chinese, Japanese, Thai, ...) come out as long runs rather
/// than dictionary words.
#[derive(Clone, Copy, Debug)]
pub struct WordTokenizer {
    segmenter: WordSegmenterBorrowed<'static>,
}

impl WordTokenizer {
    pub const fn new() -> Self {
        Self {
            segmenter: WordSegmenter::new_for_non_complex_scripts(
                WordBreakInvariantOptions::default(),
            ),
        }
    }
}

impl Default for WordTokenizer {
    fn default() -> Self {
        Self::new()
    }
}

impl Tokenizer for WordTokenizer {
    fn tokens<'a>(&self, text: &'a str) -> impl Iterator<Item = Token<'a>> {
        self.owned_tokens(text)
    }
}

impl WordTokenizer {
    /// [`Tokenizer::tokens`] without borrowing `self`, so other tokenizers
    /// can call it from closures that outlive their own borrow.
    fn owned_tokens(self, text: &str) -> impl Iterator<Item = Token<'_>> {
        let mut breaks = self.segmenter.segment_str(text);
        // The first boundary is always 0 (and there is none for "").
        let mut start = breaks.next().unwrap_or(0);
        std::iter::from_fn(move || {
            loop {
                let end = breaks.next()?;
                let span = start..end;
                start = end;
                if !breaks.is_word_like() {
                    continue;
                }
                let folded = TextFold.fold(&text[span.clone()]);
                if folded.is_empty() {
                    continue;
                }
                return Some(Token { text: folded, span });
            }
        })
    }
}

/// Words in release-style file names such as `Studio_Name.2024.01.02.Jane-Doe.1080p.mp4`.
///
/// The name is first split at ASCII punctuation (except the apostrophe) and
/// ASCII whitespace, which UAX #29 would otherwise keep inside words. Each
/// piece then goes through [`WordTokenizer`], and tokens on [`STOPLIST`]
/// (file extensions, resolutions, codecs, rip sources) are dropped.
#[derive(Clone, Copy, Debug, Default)]
pub struct FilenameTokenizer {
    words: WordTokenizer,
}

impl FilenameTokenizer {
    pub const fn new() -> Self {
        Self {
            words: WordTokenizer::new(),
        }
    }

    /// Whether a folded token is release noise rather than content.
    pub fn is_stop(token: &str) -> bool {
        STOPLIST.binary_search(&token).is_ok()
    }
}

/// Folded release-name noise, sorted for binary search. Kept short on
/// purpose: a word that might be content (`ts`, `hd`, `web`) is not here.
pub const STOPLIST: &[&str] = &[
    "1080p", "1440p", "2160p", "2k", "360p", "480p", "4k", "540p", "576p", "720p", "8k", "aac",
    "ac3", "av1", "avc", "avi", "avif", "bdrip", "bluray", "dts", "dvdrip", "flac", "flv", "gif",
    "h264", "h265", "hdr", "hdrip", "heic", "heif", "hevc", "jpeg", "jpg", "m4v", "mkv", "mov",
    "mp3", "mp4", "mpeg", "mpg", "opus", "png", "remux", "tif", "tiff", "uhd", "vp9", "webdl",
    "webm", "webp", "webrip", "wmv", "x264", "x265", "xvid", "xxx",
];

/// Every separator is one ASCII byte, which the piece offsets rely on.
fn is_separator(c: char) -> bool {
    c.is_ascii_whitespace() || (c.is_ascii_punctuation() && c != '\'')
}

impl Tokenizer for FilenameTokenizer {
    fn tokens<'a>(&self, text: &'a str) -> impl Iterator<Item = Token<'a>> {
        let words = self.words;
        let mut offset = 0;
        text.split(is_separator)
            .map(move |piece| {
                let start = offset;
                offset += piece.len() + 1;
                (start, piece)
            })
            .flat_map(move |(start, piece)| {
                words.owned_tokens(piece).map(move |token| Token {
                    text: token.text,
                    span: token.span.start + start..token.span.end + start,
                })
            })
            .filter(|token| !Self::is_stop(&token.text))
    }
}
