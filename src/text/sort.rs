use std::sync::LazyLock;

use icu_collator::{
    CollatorBorrowed, CollatorPreferences, options::CollatorOptions,
    preferences::CollationNumericOrdering,
};

pub(super) static COLLATOR: LazyLock<CollatorBorrowed<'static>> = LazyLock::new(|| {
    let mut prefs = CollatorPreferences::default();
    prefs.numeric_ordering = Some(CollationNumericOrdering::True);
    CollatorBorrowed::try_new(prefs, CollatorOptions::default())
        .expect("compiled collation data covers the root locale")
});

/// A collation key for natural ordering of names.
///
/// Keys come from the root-locale ICU collator with numeric ordering on and
/// the default (tertiary) strength. Comparing two keys bytewise gives the
/// same answer as comparing their strings with that collator, so:
///
/// - digit runs compare by value (`file 2` < `file 10`, `007` = `7` at the
///   primary level);
/// - case and accents only break ties (`apple` < `Banana` < `cherry`, and
///   `Emile` sorts next to `Émile`);
/// - strings the collator considers equal get equal keys, so callers need
///   their own tiebreak (the catalogue uses ids).
///
/// Keys are only stable for one build: an ICU4X or Unicode update may change
/// them, so they must be recomputed rather than stored durably. Cursors that
/// carry key bytes may go stale across upgrades, which only costs a page.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SortKey(Box<[u8]>);

impl SortKey {
    /// Computes the key for `text`.
    pub fn new(text: &str) -> Self {
        let mut bytes = Vec::new();
        let Ok(()) = COLLATOR.write_sort_key_to(text, &mut bytes);
        Self(bytes.into_boxed_slice())
    }

    /// Rebuilds a key from bytes produced by [`SortKey::as_bytes`], for
    /// instance from a cursor. Any bytes are accepted; they are only ever
    /// compared.
    pub fn from_bytes(bytes: Box<[u8]>) -> Self {
        Self(bytes)
    }

    /// The raw key bytes, ordered bytewise.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}
