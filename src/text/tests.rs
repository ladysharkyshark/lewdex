use std::{borrow::Cow, cmp::Ordering};

use icu_properties::{CodePointMapData, props::GeneralCategory};
use proptest::prelude::*;

use super::{SortKey, TextFold, sort::COLLATOR};

fn fold(s: &str) -> String {
    TextFold.fold(s).into_owned()
}

// ---- TextFold ----------------------------------------------------------

/// Names that have tripped up folding elsewhere, with what we expect.
const TRICKY_FOLDS: &[(&str, &str, &str)] = &[
    ("ascii lower", "jane doe", "jane doe"),
    ("ascii upper", "JANE Doe", "jane doe"),
    ("acute", "Émilie", "emilie"),
    ("decomposed input", "Zoe\u{0308}", "zoe"),
    ("precomposed input", "Zoë", "zoe"),
    ("ring above", "Ångström", "angstrom"),
    ("sharp s", "Straße", "strasse"),
    ("capital sharp s", "STRAẞE", "strasse"),
    ("dotted capital I", "İstanbul", "istanbul"),
    ("dotless i stays", "ılık", "ılık"),
    ("greek final sigma", "ΣΊΣΥΦΟΣ", "σισυφοσ"),
    ("greek small final sigma", "σίσυφος", "σισυφοσ"),
    ("cyrillic", "Ёлка", "елка"),
    ("cyrillic short i keeps breve", "Йога", "иога"),
    ("vietnamese stacked marks", "Nguyễn", "nguyen"),
    ("stroke letters keep identity", "Łódź", "łodz"),
    ("slashed o keeps identity", "Øyvind", "øyvind"),
    ("ash keeps identity", "Æsir", "æsir"),
    ("fi ligature", "ﬁlm", "film"),
    ("fullwidth stays fullwidth", "Ｒｅｍｉｘ", "ｒｅｍｉｘ"),
    ("hangul stays composed", "한국어", "한국어"),
    ("japanese untouched", "東京", "東京"),
    ("kana voicing mark dropped", "ガ", "カ"),
    ("emoji untouched", "🔥 Hot", "🔥 hot"),
    ("lone combining mark", "\u{0301}", ""),
    ("empty", "", ""),
    ("cherokee folds to upper", "ꭰ", "Ꭰ"),
];

#[test]
fn tricky_folds() {
    let mut failures = Vec::new();
    for &(what, input, want) in TRICKY_FOLDS {
        let got = fold(input);
        if got != want {
            failures.push(format!(
                "{what}: {input:?} folded to {got:?}, want {want:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn fold_borrows_when_unchanged() {
    assert!(matches!(TextFold.fold("already folded"), Cow::Borrowed(_)));
    assert!(matches!(TextFold.fold("łodz"), Cow::Borrowed(_)));
    assert!(matches!(TextFold.fold("Upper"), Cow::Owned(_)));
    assert!(matches!(TextFold.fold("café"), Cow::Owned(_)));
}

proptest! {
    #[test]
    fn fold_is_idempotent(s in any::<String>()) {
        let once = fold(&s);
        prop_assert_eq!(fold(&once), once);
    }

    #[test]
    fn fold_leaves_no_nonspacing_marks(s in any::<String>()) {
        let gc = CodePointMapData::<GeneralCategory>::new();
        prop_assert!(fold(&s).chars().all(|c| gc.get(c) != GeneralCategory::NonspacingMark));
    }

    #[test]
    fn fold_borrows_exactly_when_unchanged(s in any::<String>()) {
        let folded = TextFold.fold(&s);
        prop_assert_eq!(matches!(folded, Cow::Borrowed(_)), folded == s);
    }

    #[test]
    fn ascii_fast_path_matches_icu(s in "[ -~]*") {
        // Push one non-ASCII char through the slow path and compare.
        let slow = fold(&format!("{s}é"));
        prop_assert_eq!(fold(&s) + "e", slow);
    }
}

// ---- SortKey -----------------------------------------------------------

fn sorted_by_key(names: &[&str]) -> Vec<String> {
    let mut v: Vec<&str> = names.to_vec();
    v.reverse();
    v.sort_by_cached_key(|s| SortKey::new(s));
    v.into_iter().map(str::to_owned).collect()
}

#[test]
fn numbers_sort_by_value() {
    let want = [
        "Scene 1",
        "Scene 2",
        "Scene 9",
        "Scene 10",
        "scene 11",
        "Scene 100",
        "Scene 1000",
    ];
    assert_eq!(sorted_by_key(&want), want);
}

#[test]
fn case_and_accents_only_break_ties() {
    let want = ["apple", "Banana", "cherry", "Ema", "Emile", "Émile", "Emma"];
    assert_eq!(sorted_by_key(&want), want);
}

#[test]
fn leading_zeros_and_mixed_runs() {
    let want = [
        "clip2.mp4",
        "clip02.mp4",
        "clip10.mp4",
        "clip10a.mp4",
        "clip10b.mp4",
        "clip11.mp4",
        "v1.9",
        "v1.10",
    ];
    // Equal-valued digit runs ("2", "02") tie at the primary level; the
    // collator orders them consistently, so only check the order we promise.
    let got = sorted_by_key(&want);
    let pos = |s: &str| got.iter().position(|g| g == s).unwrap();
    assert!(pos("clip2.mp4") < pos("clip10.mp4"));
    assert!(pos("clip02.mp4") < pos("clip10.mp4"));
    assert!(pos("clip10.mp4") < pos("clip10a.mp4"));
    assert!(pos("clip10a.mp4") < pos("clip10b.mp4"));
    assert!(pos("clip10b.mp4") < pos("clip11.mp4"));
    assert!(pos("v1.9") < pos("v1.10"));
}

#[test]
fn sort_key_round_trips_through_bytes() {
    let key = SortKey::new("Jane Doe 2024");
    let back = SortKey::from_bytes(key.as_bytes().into());
    assert_eq!(back, key);
    assert_eq!(SortKey::new(""), SortKey::new(""));
}

proptest! {
    #[test]
    fn sort_keys_agree_with_collator(a in any::<String>(), b in any::<String>()) {
        prop_assert_eq!(SortKey::new(&a).cmp(&SortKey::new(&b)), COLLATOR.compare(&a, &b));
    }

    #[test]
    fn sort_keys_agree_with_collator_on_names(a in "[a-cA-C0-9 éÉ.]{0,8}", b in "[a-cA-C0-9 éÉ.]{0,8}") {
        prop_assert_eq!(SortKey::new(&a).cmp(&SortKey::new(&b)), COLLATOR.compare(&a, &b));
    }
}

#[test]
fn sort_keys_are_total_on_distinct_case() {
    // Tertiary strength separates case, so these are not equal.
    assert_ne!(SortKey::new("a").cmp(&SortKey::new("A")), Ordering::Equal);
}

#[test]
fn types_are_send_sync() {
    fn assert<T: Send + Sync>() {}
    assert::<TextFold>();
    assert::<SortKey>();
}
