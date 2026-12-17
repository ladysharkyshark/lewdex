use std::borrow::Cow;

use icu_casemap::{CaseMapper, CaseMapperBorrowed};
use icu_normalizer::{ComposingNormalizerBorrowed, DecomposingNormalizerBorrowed};
use icu_properties::{CodePointMapData, CodePointMapDataBorrowed, props::GeneralCategory};

const CASE: CaseMapperBorrowed<'static> = CaseMapper::new();
const NFD: DecomposingNormalizerBorrowed<'static> = DecomposingNormalizerBorrowed::new_nfd();
const NFC: ComposingNormalizerBorrowed<'static> = ComposingNormalizerBorrowed::new_nfc();
const CATEGORY: CodePointMapDataBorrowed<'static, GeneralCategory> =
    CodePointMapData::<GeneralCategory>::new();

/// Folds text into the form that search compares.
///
/// The steps are, in order:
///
/// 1. Full Unicode case folding (`Straße` becomes `strasse`, `ﬁ` becomes
///    `fi`, final sigma becomes `σ`).
/// 2. Canonical decomposition (NFD), so accents become separate marks.
/// 3. Dropping every non-spacing mark (`General_Category=Mn`), which removes
///    accents from Latin, Greek and Cyrillic text. This also removes the dot
///    that folding gives `İ`, so `İstanbul` becomes `istanbul`.
/// 4. Canonical composition (NFC) of what is left, so a character that is
///    not a base plus Mn marks (a Hangul syllable, say) stays one character
///    and typo distances count it once.
///
/// Letters with no decomposition keep their identity: `ł`, `ø`, `đ` and
/// `æ` are not changed to `l`, `o`, `d` or `ae`. Compatibility forms other
/// than the ones case folding handles (fullwidth letters, for instance) are
/// also kept, because the plan calls for NFD, not NFKD.
#[derive(Clone, Copy, Debug, Default)]
pub struct TextFold;

impl TextFold {
    /// Folds `text`, borrowing it when it is already folded.
    pub fn fold<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if text.is_ascii() {
            // ASCII folds to its ASCII lowercase and has no marks.
            return if text.bytes().any(|b| b.is_ascii_uppercase()) {
                Cow::Owned(text.to_ascii_lowercase())
            } else {
                Cow::Borrowed(text)
            };
        }
        let folded = CASE.fold_string(text);
        let decomposed = NFD.normalize(&folded);
        let stripped: String = decomposed
            .chars()
            .filter(|&c| CATEGORY.get(c) != GeneralCategory::NonspacingMark)
            .collect();
        let composed = NFC.normalize(&stripped);
        if composed == text {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(composed.into_owned())
        }
    }
}
