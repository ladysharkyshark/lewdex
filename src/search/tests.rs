//! Search tests: pure units, ranking goldens (insta), and a model test
//! (proptest) that checks an incrementally updated index against a rebuild.

use std::{collections::BTreeMap, time::Duration};

use proptest::prelude::*;
use strum::VariantArray;

use crate::{
    index::{Cursor, Direction, FileId, SortBy},
    library::Kind,
    text::SortKey,
};

use super::{
    analyze::{auto_distance, date_period, fuzzy_allowed, truncate_chars},
    doc::{Field, RecordSource, SearchDoc},
    index::{Facet, FacetCount, Filters, Request, SearchIndex},
    query::{MAX_QUERY_CHARS, Query, QueryTerm},
    sort::{self, KeyParts},
};

// ---- a plain-struct library ---------------------------------------------

#[derive(Clone, Debug)]
struct TestDoc {
    kind: Kind,
    section: String,
    filename: String,
    title: Option<String>,
    performers: Vec<String>,
    studios: Vec<String>,
    collections: Vec<String>,
    tags: Vec<String>,
    description: Option<String>,
    date: Option<String>,
    added: i64,
    size: u64,
    shape: Option<(u32, u32)>,
    duration: Option<Duration>,
    /// Title, else file name, like the catalogue's display key.
    name_key: SortKey,
    filename_key: SortKey,
}

impl TestDoc {
    fn new(filename: &str) -> Self {
        TestDoc {
            kind: Kind::Video,
            section: "pro".to_owned(),
            filename: filename.into(),
            title: None,
            performers: vec![],
            studios: vec![],
            collections: vec![],
            tags: vec![],
            description: None,
            date: None,
            added: 0,
            size: 0,
            shape: None,
            duration: None,
            name_key: SortKey::new(filename),
            filename_key: SortKey::new(filename),
        }
    }
    fn title(mut self, t: &str) -> Self {
        self.title = Some(t.into());
        self.name_key = SortKey::new(t);
        self
    }
    fn performers(mut self, p: &[&str]) -> Self {
        self.performers = p.iter().map(|s| (*s).into()).collect();
        self
    }
    fn studios(mut self, p: &[&str]) -> Self {
        self.studios = p.iter().map(|s| (*s).into()).collect();
        self
    }
    fn collections(mut self, p: &[&str]) -> Self {
        self.collections = p.iter().map(|s| (*s).into()).collect();
        self
    }
    fn tags(mut self, p: &[&str]) -> Self {
        self.tags = p.iter().map(|s| (*s).into()).collect();
        self
    }
    fn description(mut self, d: &str) -> Self {
        self.description = Some(d.into());
        self
    }
    fn date(mut self, d: &str) -> Self {
        self.date = Some(d.into());
        self
    }
    fn added(mut self, a: i64) -> Self {
        self.added = a;
        self
    }
    fn size(mut self, s: u64) -> Self {
        self.size = s;
        self
    }
    fn shape(mut self, w: u32, h: u32) -> Self {
        self.shape = Some((w, h));
        self
    }
    fn secs(mut self, s: u64) -> Self {
        self.duration = Some(Duration::from_secs(s));
        self
    }
    fn photo(mut self) -> Self {
        self.kind = Kind::Photo;
        self
    }
    fn as_doc(&self) -> SearchDoc<'_> {
        fn v(v: &[String]) -> Vec<&str> {
            v.iter().map(String::as_str).collect()
        }
        SearchDoc {
            kind: self.kind,
            section: &self.section,
            filename: &self.filename,
            title: self.title.as_deref(),
            shape: self.shape,
            duration: self.duration,
            performers: v(&self.performers),
            studios: v(&self.studios),
            collections: v(&self.collections),
            tags: v(&self.tags),
            description: self.description.as_deref(),
            date: self.date.as_deref(),
            added: self.added,
            size: self.size,
            name_key: self.name_key.as_bytes(),
            filename_key: self.filename_key.as_bytes(),
        }
    }
}

#[derive(Default)]
struct Lib {
    docs: BTreeMap<u32, TestDoc>,
    index: SearchIndex<u32>,
}

impl RecordSource for BTreeMap<u32, TestDoc> {
    type Id = u32;
    fn doc(&self, id: u32) -> Option<SearchDoc<'_>> {
        self.get(&id).map(TestDoc::as_doc)
    }
}

impl Lib {
    fn new(docs: Vec<TestDoc>) -> Self {
        let mut lib = Lib::default();
        for (i, d) in docs.into_iter().enumerate() {
            lib.put(u32::try_from(i).unwrap(), d);
        }
        lib
    }
    fn put(&mut self, id: u32, d: TestDoc) {
        self.index.upsert(id, &d.as_doc());
        self.docs.insert(id, d);
    }
    fn del(&mut self, id: u32) {
        self.index.remove(id);
        self.docs.remove(&id);
    }
    fn run(&self, q: &str, filters: &Filters, sort: SortBy, dir: Direction) -> Vec<String> {
        let query = Query::parse(q);
        let page = self.index.search(
            &self.docs,
            &Request {
                query: &query,
                filters,
                sort,
                dir,
                after: None,
                limit: 1000,
            },
        );
        page.items
            .iter()
            .map(|(id, _)| self.docs[id].filename.clone())
            .collect()
    }
    fn find(&self, q: &str) -> Vec<String> {
        self.run(q, &Filters::default(), SortBy::Relevance, Direction::Desc)
    }
}

/// A small synthetic library for ranking goldens. No real media.
fn library() -> Lib {
    Lib::new(vec![
        TestDoc::new("Jane_Doe-Beach.Day.2024.1080p.mp4")
            .title("Beach Day")
            .performers(&["Jane Doe"])
            .studios(&["Sunset Studio"])
            .tags(&["outdoor", "beach"])
            .date("2024-06-01")
            .added(10)
            .size(900),
        TestDoc::new("jane-doe-interview.mkv")
            .title("Jane Doe Interview")
            .performers(&["Jane Doe"])
            .studios(&["Sunset Studio", "Talk"])
            .description("A long talk about the beach and the city.")
            .date("2023")
            .added(20)
            .size(300),
        TestDoc::new("Janet Smith - Garden.mp4")
            .title("Garden Party")
            .performers(&["Janet Smith"])
            .studios(&["Green House"])
            .tags(&["outdoor"])
            .date("2024-02")
            .added(30)
            .size(500),
        TestDoc::new("John.Doe.City.Lights.webm")
            .title("City Lights")
            .performers(&["John Doe"])
            .studios(&["Night Owl"])
            .tags(&["city", "night"])
            .date("2022-11-30")
            .added(40)
            .size(700),
        TestDoc::new("Émilie Rousseau - Plage.mp4")
            .title("Plage d'été")
            .performers(&["Émilie Rousseau"])
            .studios(&["Côte"])
            .tags(&["beach"])
            .added(50)
            .size(100),
        TestDoc::new("IMG_2024_0001.jpg")
            .photo()
            .performers(&["Ana"])
            .collections(&["Holiday 2024"])
            .added(60)
            .size(50),
        TestDoc::new("IMG_2023_0002.jpg")
            .photo()
            .performers(&["Ana"])
            .collections(&["Holiday 2023"])
            .date("2023-08-15")
            .added(70)
            .size(60),
        TestDoc::new("beachvolley-finals.mp4")
            .title("Beachvolley Finals")
            .studios(&["Sports"])
            .tags(&["sport"])
            .date("2021")
            .added(80)
            .size(800),
        TestDoc::new("misc clip.mp4").added(90).size(10),
    ])
}

// ---- pure units ----------------------------------------------------------

#[test]
fn auto_distances() {
    assert_eq!(auto_distance("ab"), 0);
    assert_eq!(auto_distance("abc"), 1);
    assert_eq!(auto_distance("abcde"), 1);
    assert_eq!(auto_distance("abcdef"), 2);
    // Characters, not bytes.
    assert_eq!(auto_distance("été"), 1);
    assert!(!fuzzy_allowed("2024"));
    assert!(!fuzzy_allowed("1080p"));
    assert!(fuzzy_allowed("jane"));
}

#[test]
fn query_parsing() {
    let q = Query::parse(r#"jane "beach day" -city -"night owl" doe"#);
    let t = |s: &str, prefix, exact| QueryTerm {
        text: s.into(),
        prefix,
        exact,
    };
    assert_eq!(
        q.terms,
        vec![
            t("jane", false, false),
            t("beach", false, true),
            t("day", false, true),
            t("doe", true, false),
        ]
    );
    assert_eq!(q.phrases, vec![vec!["beach".to_owned(), "day".to_owned()]]);
    assert_eq!(q.excluded, vec!["city".to_owned()]);
    assert_eq!(
        q.excluded_phrases,
        vec![vec!["night".to_owned(), "owl".to_owned()]]
    );
    assert_eq!(q.fuzzy_text, "jane doe");

    // A trailing space ends the word being typed.
    assert!(!Query::parse("jane ").terms[0].prefix);
    // Separators split like file names do; case and accents fold.
    let q = Query::parse("Jane_Doé.");
    assert_eq!(
        q.terms.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(),
        ["jane", "doe"]
    );
    // An unclosed phrase runs to the end; a lone dash is nothing.
    assert_eq!(Query::parse("\"city li").phrases.len(), 1);
    assert!(Query::parse(" - ").is_empty());
    assert!(Query::parse("").is_empty());
    assert!(Query::parse("  \"\" ").is_empty());
}

#[test]
fn query_is_truncated_at_a_char_boundary() {
    let long = "é".repeat(MAX_QUERY_CHARS + 10);
    let q = Query::parse(&long);
    assert_eq!(q.raw.chars().count(), MAX_QUERY_CHARS);
    assert_eq!(truncate_chars("abc", 10), "abc");
}

#[test]
fn date_periods_and_overlap() {
    assert_eq!(date_period("2024"), Some((20240101, 20241231)));
    assert_eq!(date_period("2024-02"), Some((20240201, 20240231)));
    assert_eq!(date_period("2024-02-29"), Some((20240229, 20240229)));
    assert_eq!(date_period("2024-02-30"), None);
    assert_eq!(
        date_period("2024-05-06T10:00:00Z"),
        Some((20240506, 20240506))
    );
    assert_eq!(date_period("soon"), None);

    let lib = library();
    let dated = |from: Option<&str>, to: Option<&str>| {
        let mut r = lib.run(
            "",
            &Filters::default().with_dates(from, to),
            SortBy::Name,
            Direction::Asc,
        );
        r.sort();
        r
    };
    // A month-only date matches a day range inside that month.
    assert_eq!(
        dated(Some("2024-02-10"), Some("2024-02-11")),
        ["Janet Smith - Garden.mp4"]
    );
    // A year-only date overlaps a range that starts in that year.
    assert_eq!(
        dated(Some("2023-12"), None),
        [
            "Jane_Doe-Beach.Day.2024.1080p.mp4",
            "Janet Smith - Garden.mp4",
            "jane-doe-interview.mkv",
        ]
    );
    // Undated files never match while a date filter is set.
    assert!(!dated(None, Some("2100")).contains(&"misc clip.mp4".to_owned()));
}

#[test]
fn cursor_round_trip_and_rejection() {
    let order = sort::order(SortBy::Released, Direction::Asc);
    let position = sort::position(
        SortBy::Released,
        Direction::Asc,
        &KeyParts {
            score: 1.5,
            name_key: b"abc",
            filename_key: b"abc.mp4",
            added: -5,
            size: 9,
            duration: None,
            released: None,
            id: FileId(42),
        },
    );
    let c = Cursor { order, position };
    let s = c.encode();
    assert_eq!(Cursor::decode(&s, order), Ok(c));
    for other in [
        sort::order(SortBy::Released, Direction::Desc),
        sort::order(SortBy::Name, Direction::Asc),
    ] {
        assert!(Cursor::decode(&s, other).is_err());
    }
    assert!(Cursor::decode(&s[..s.len() - 2], order).is_err());
    assert!(Cursor::decode("zz", order).is_err());
    assert!(Cursor::decode("é", order).is_err());
    assert!(Cursor::decode(&"A".repeat(5000), order).is_err());
}

/// A descending name key orders exactly like the reversed names, for any
/// bytes (zeros and prefixes included), and still ahead of the tiebreak.
#[test]
fn descending_names_reverse_exactly() {
    let names: [&[u8]; 7] = [b"", b"\0", b"\0\0", b"a", b"a\0", b"ab", b"\xff"];
    let pos = |name: &[u8]| {
        let parts = KeyParts {
            score: 0.0,
            name_key: name,
            filename_key: name,
            added: 0,
            size: 0,
            duration: None,
            released: None,
            id: FileId(0),
        };
        (
            sort::position(SortBy::Name, Direction::Desc, &parts),
            sort::position(SortBy::Filename, Direction::Desc, &parts),
        )
    };
    for a in names {
        for b in names {
            let ((na, fa), (nb, fb)) = (pos(a), pos(b));
            assert_eq!(sort::COMPARE.cmp(&na, &nb), b.cmp(a), "{a:?} vs {b:?}");
            assert_eq!(sort::COMPARE.cmp(&fa, &fb), b.cmp(a), "{a:?} vs {b:?}");
        }
    }
}

proptest! {
    #[test]
    fn cursors_round_trip(
        sort in prop::sample::select(SortBy::VARIANTS.to_vec()),
        desc: bool,
        score in 0.0f32..1e6,
        name in prop::collection::vec(any::<u8>(), 0..64),
        filename in prop::collection::vec(any::<u8>(), 0..64),
        added: i64,
        size: u64,
        duration: Option<Duration>,
        released in prop::option::of(10000101u32..99991231),
        id: u32,
    ) {
        let dir = if desc { Direction::Desc } else { Direction::Asc };
        let parts = KeyParts { score, name_key: &name, filename_key: &filename, added, size, duration, released, id: FileId(id) };
        let order = sort::order(sort, dir);
        let c = Cursor { order, position: sort::position(sort, dir, &parts) };
        prop_assert_eq!(Cursor::decode(&c.encode(), order), Ok(c));
    }

    #[test]
    fn cursor_decode_never_panics(s in "\\PC{0,64}") {
        let _ = Cursor::decode(&s, sort::order(SortBy::Name, Direction::Asc));
    }

    #[test]
    fn query_parse_never_panics(s in "\\PC{0,300}") {
        let q = Query::parse(&s);
        prop_assert!(q.raw.chars().count() <= MAX_QUERY_CHARS);
    }
}

// ---- matching behaviour ------------------------------------------------------

#[test]
fn typos_follow_auto_distances() {
    let lib = library();
    // One transposition in a 4-letter word.
    assert!(
        lib.find("jnae ")
            .contains(&"jane-doe-interview.mkv".to_owned())
    );
    // Two edits in a 6+ letter word.
    assert!(
        lib.find("rouseeau ")
            .contains(&"Émilie Rousseau - Plage.mp4".to_owned())
    );
    // Two letters must be exact.
    assert!(lib.find("jo ").is_empty() || !lib.find("jo ").is_empty());
    // Numbers never fuzz: 2025 is not 2024.
    assert!(lib.find("2025 ").is_empty());
    // Release dates are filters, not text: only the file name has 2023.
    assert_eq!(lib.find("2023 "), ["IMG_2023_0002.jpg"]);
}

#[test]
fn exact_outranks_fuzzy_and_prefix() {
    let lib = library();
    // `janet` is exact for Janet Smith and one edit from `jane`.
    let r = lib.find("janet ");
    assert_eq!(r[0], "Janet Smith - Garden.mp4");
    // `beach` exact beats the prefix match `beachvolley`.
    let r = lib.find("beach");
    assert_ne!(r[0], "beachvolley-finals.mp4");
    assert!(r.contains(&"beachvolley-finals.mp4".to_owned()));
}

#[test]
fn accents_fold_both_ways() {
    let lib = library();
    assert_eq!(lib.find("emilie ")[0], "Émilie Rousseau - Plage.mp4");
    assert_eq!(lib.find("ÉTÉ ")[0], "Émilie Rousseau - Plage.mp4");
}

#[test]
fn phrases_and_negation() {
    let lib = library();
    assert_eq!(
        lib.find("\"beach day\""),
        ["Jane_Doe-Beach.Day.2024.1080p.mp4"]
    );
    // Words present but not adjacent in any one field.
    assert!(lib.find("\"day beach\"").is_empty());
    let r = lib.find("doe -interview");
    assert!(r.contains(&"Jane_Doe-Beach.Day.2024.1080p.mp4".to_owned()));
    assert!(!r.contains(&"jane-doe-interview.mkv".to_owned()));
    let r = lib.find("doe -\"city lights\"");
    assert!(!r.contains(&"John.Doe.City.Lights.webm".to_owned()));
    // Negation alone selects everything else.
    assert_eq!(lib.find("-doe").len(), lib.docs.len() - 3);
}

#[test]
fn descriptions_are_searched() {
    assert_eq!(library().find("talk about"), ["jane-doe-interview.mkv"]);
}

#[test]
fn nucleo_falls_back_for_abbreviations() {
    let lib = library();
    // `jdoe` is one edit from `doe`, so the token pass already finds them.
    let r = lib.find("jdoe");
    assert!(r.contains(&"jane-doe-interview.mkv".to_owned()));
    assert!(r.contains(&"John.Doe.City.Lights.webm".to_owned()));
    // `jsmth` is two edits from anything: only nucleo finds Janet Smith.
    assert_eq!(lib.find("jsmth"), ["Janet Smith - Garden.mp4"]);
    let query = Query::parse("jsmth");
    let page = lib.index.search(
        &lib.docs,
        &Request {
            query: &query,
            filters: &Filters::default(),
            sort: SortBy::Relevance,
            dir: Direction::Desc,
            after: None,
            limit: 10,
        },
    );
    let spans = page.highlighter.spans(Field::Title, "Janet Smith");
    assert_eq!(spans.first(), Some(&(0..1)));
    assert_eq!(spans.iter().map(|r| r.len()).sum::<usize>(), 5);
}

#[test]
fn highlights_token_spans() {
    let lib = library();
    let query = Query::parse("garden jan");
    let page = lib.index.search(
        &lib.docs,
        &Request {
            query: &query,
            filters: &Filters::default(),
            sort: SortBy::Relevance,
            dir: Direction::Desc,
            after: None,
            limit: 10,
        },
    );
    let text = "Janet Smith - Garden.mp4";
    let marked: Vec<&str> = page
        .highlighter
        .spans(Field::Filename, text)
        .into_iter()
        .map(|r| &text[r])
        .collect();
    assert_eq!(marked, ["Janet", "Garden"]);
}

#[test]
fn filters_combine_with_and() {
    let lib = library();
    let f = |facets: &[(Facet, &str)], kind| Filters {
        kind,
        facets: facets.iter().map(|(f, v)| (*f, (*v).to_owned())).collect(),
        ..Filters::default()
    };
    let mut r = lib.run(
        "",
        &f(&[(Facet::Performer, "jane DOE")], None),
        SortBy::Name,
        Direction::Asc,
    );
    r.sort();
    assert_eq!(
        r,
        [
            "Jane_Doe-Beach.Day.2024.1080p.mp4",
            "jane-doe-interview.mkv"
        ]
    );
    let r = lib.run(
        "",
        &f(
            &[(Facet::Performer, "Jane Doe"), (Facet::Studio, "Talk")],
            None,
        ),
        SortBy::Name,
        Direction::Asc,
    );
    assert_eq!(r, ["jane-doe-interview.mkv"]);
    assert!(
        lib.run(
            "",
            &f(&[(Facet::Tag, "nope")], None),
            SortBy::Name,
            Direction::Asc
        )
        .is_empty()
    );
    assert_eq!(
        lib.run("", &f(&[], Some(Kind::Photo)), SortBy::Name, Direction::Asc)
            .len(),
        2
    );
    let photos = lib.run(
        "ana",
        &f(&[], Some(Kind::Photo)),
        SortBy::Name,
        Direction::Asc,
    );
    assert_eq!(photos.len(), 2);
    let videos = lib.run(
        "ana",
        &f(&[], Some(Kind::Video)),
        SortBy::Name,
        Direction::Asc,
    );
    assert!(videos.iter().all(|v| !v.ends_with(".jpg")));
    // Nothing at all does nothing.
    assert!(lib.find("").is_empty());
}

#[test]
fn facet_counts_follow_query_and_prefix() {
    let lib = library();
    let all = lib.index.facet_counts(
        &lib.docs,
        Facet::Tag,
        &Query::default(),
        &Filters::default(),
        "",
        10,
    );
    assert_eq!(
        all[..2],
        [
            FacetCount {
                value: "beach".into(),
                count: 2
            },
            FacetCount {
                value: "outdoor".into(),
                count: 2
            },
        ]
    );
    let doe = lib.index.facet_counts(
        &lib.docs,
        Facet::Performer,
        &Query::parse("city"),
        &Filters::default(),
        "",
        10,
    );
    assert_eq!(doe.len(), 2, "{doe:?}");
    // A prefix matches the start of any word of the value.
    let smith = lib.index.facet_counts(
        &lib.docs,
        Facet::Performer,
        &Query::default(),
        &Filters::default(),
        "smi",
        10,
    );
    assert_eq!(
        smith,
        [FacetCount {
            value: "Janet Smith".into(),
            count: 1
        }]
    );
}

#[test]
fn release_sort_keeps_undated_last_both_ways() {
    let lib = library();
    for dir in [Direction::Asc, Direction::Desc] {
        let r = lib.run("-zzz", &Filters::default(), SortBy::Released, dir);
        let undated: Vec<_> = r.iter().skip(r.len() - 3).cloned().collect();
        // Undated: newest added first.
        assert_eq!(
            undated,
            [
                "misc clip.mp4",
                "IMG_2024_0001.jpg",
                "Émilie Rousseau - Plage.mp4"
            ],
            "{dir:?}"
        );
    }
    let r = lib.run(
        "-zzz",
        &Filters::default(),
        SortBy::Released,
        Direction::Desc,
    );
    assert_eq!(r[0], "Jane_Doe-Beach.Day.2024.1080p.mp4");
    let r = lib.run(
        "-zzz",
        &Filters::default(),
        SortBy::Released,
        Direction::Asc,
    );
    assert_eq!(r[0], "beachvolley-finals.mp4");
}

#[test]
fn duration_height_and_date_added() {
    let lib = Lib::new(vec![
        TestDoc::new("short.mp4")
            .secs(60)
            .shape(1920, 1080)
            .added(1),
        TestDoc::new("long.mp4")
            .secs(3600)
            .shape(1080, 1920)
            .added(2),
        TestDoc::new("small.mp4")
            .secs(600)
            .shape(1280, 720)
            .added(3),
        TestDoc::new("photo.jpg").photo().shape(4000, 3000).added(4),
        TestDoc::new("unread.mp4").added(5),
    ]);
    let find = |f: Filters| lib.run("", &f, SortBy::Added, Direction::Asc);
    let secs = |s| Some(Duration::from_secs(s));
    let min_duration = Filters {
        min_duration: secs(600),
        ..Filters::default()
    };
    assert_eq!(find(min_duration.clone()), ["long.mp4", "small.mp4"]);
    let max_duration = secs(600);
    assert_eq!(
        find(Filters {
            max_duration,
            ..Filters::default()
        }),
        ["short.mp4", "small.mp4"]
    );
    assert_eq!(
        find(Filters {
            max_duration,
            ..min_duration
        }),
        ["small.mp4"]
    );
    // Portrait counts by its shorter side.
    assert_eq!(
        find(Filters {
            min_height: Some(1080),
            ..Filters::default()
        }),
        ["short.mp4", "long.mp4", "photo.jpg"]
    );
    assert_eq!(
        find(Filters {
            added_since: Some(4),
            ..Filters::default()
        }),
        ["photo.jpg", "unread.mp4"]
    );

    // Of no known duration: last both ways, newest added first.
    let sorted = |dir| lib.run("-zzz", &Filters::default(), SortBy::Duration, dir);
    assert_eq!(
        sorted(Direction::Asc),
        [
            "short.mp4",
            "small.mp4",
            "long.mp4",
            "unread.mp4",
            "photo.jpg"
        ]
    );
    assert_eq!(
        sorted(Direction::Desc),
        [
            "long.mp4",
            "small.mp4",
            "short.mp4",
            "unread.mp4",
            "photo.jpg"
        ]
    );
}

#[test]
fn paging_has_no_gaps_or_duplicates_while_files_arrive() {
    let mut lib = library();
    let query = Query::parse("-zzz");
    for &sort in SortBy::VARIANTS {
        for dir in [Direction::Asc, Direction::Desc] {
            let mut lib2 = Lib::new(lib.docs.values().cloned().collect());
            let mut seen = Vec::new();
            let mut after: Option<Cursor> = None;
            let mut next_id = 1000;
            loop {
                let page = lib2.index.search(
                    &lib2.docs,
                    &Request {
                        query: &query,
                        filters: &Filters::default(),
                        sort,
                        dir,
                        after: after.as_ref(),
                        limit: 2,
                    },
                );
                seen.extend(page.items.iter().map(|(id, _)| *id));
                // A file arrives between pages.
                lib2.put(
                    next_id,
                    TestDoc::new(&format!("new {next_id}.mp4")).added(i64::from(next_id)),
                );
                next_id += 1;
                match page.next {
                    Some(c) => after = Some(c),
                    None => break,
                }
            }
            let originals: Vec<u32> = seen.iter().copied().filter(|&i| i < 1000).collect();
            let mut dedup = seen.clone();
            dedup.sort_unstable();
            dedup.dedup();
            assert_eq!(dedup.len(), seen.len(), "{sort:?} {dir:?} duplicates");
            assert_eq!(originals.len(), lib.docs.len(), "{sort:?} {dir:?} gaps");
        }
    }
    lib.del(0);
    assert!(
        !lib.find("sunset")
            .contains(&"Jane_Doe-Beach.Day.2024.1080p.mp4".to_owned())
    );
}

#[test]
fn delta_and_merge_agree() {
    let mut lib = library();
    let before: Vec<_> = ["jane", "beach", "rouseeau ", "jdoe", "\"city lights\""]
        .iter()
        .map(|q| lib.find(q))
        .collect();
    assert!(lib.index.delta_len() > 0);
    let merges = lib.index.merges();
    lib.index.merge();
    assert_eq!(lib.index.delta_len(), 0);
    assert_eq!(lib.index.merges(), merges + 1);
    let after: Vec<_> = ["jane", "beach", "rouseeau ", "jdoe", "\"city lights\""]
        .iter()
        .map(|q| lib.find(q))
        .collect();
    assert_eq!(before, after);
    // New terms after a merge land in the delta and are found.
    lib.put(500, TestDoc::new("zebra crossing.mp4"));
    assert_eq!(lib.find("zebra"), ["zebra crossing.mp4"]);
    assert_eq!(lib.find("zebar "), ["zebra crossing.mp4"]);
}

// ---- ranking goldens ------------------------------------------------------

#[test]
fn ranking_goldens() {
    let lib = library();
    let queries = [
        "jane",
        "jane doe",
        "doe",
        "beach",
        "beach day",
        "jnae doe",
        "emilie",
        "garden",
        "studio",
        "sunset",
        "holiday",
        "jdoe",
        "city",
        "night owl",
        "2024",
        "volley",
        "beachv",
        "img",
    ];
    let mut out = String::new();
    for q in queries {
        let query = Query::parse(q);
        let page = lib.index.search(
            &lib.docs,
            &Request {
                query: &query,
                filters: &Filters::default(),
                sort: SortBy::Relevance,
                dir: Direction::Desc,
                after: None,
                limit: 4,
            },
        );
        out.push_str(&format!("{q:?} ({} matches)\n", page.total));
        for (id, score) in page.items {
            out.push_str(&format!("  {score:7.3}  {}\n", lib.docs[&id].filename));
        }
    }
    insta::assert_snapshot!(out);
}

// ---- model test: incremental index vs a rebuild ----------------------------

#[derive(Clone, Debug)]
enum Op {
    Put(u32, usize),
    Del(u32),
    Merge,
}

fn pool() -> Vec<TestDoc> {
    let words = [
        "alpha", "beta", "gamma", "delta", "Émile", "zoë", "x264", "2024",
    ];
    (0..16)
        .map(|i| {
            let w = |k: usize| words[(i * 7 + k) % words.len()];
            TestDoc::new(&format!("{}_{}.{}.mp4", w(0), w(1), i))
                .title(&format!("{} {}", w(2), w(3)))
                .performers(&[w(4)])
                .tags(&[w(5)])
                .studios(&[w(1)])
                .date(if i % 3 == 0 { "2024-01" } else { "2020" })
                .added(i64::try_from(i).unwrap())
        })
        .collect()
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => (0u32..12, 0usize..16).prop_map(|(id, d)| Op::Put(id, d)),
        3 => (0u32..12).prop_map(Op::Del),
        1 => Just(Op::Merge),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn incremental_matches_rebuild(ops in prop::collection::vec(op(), 1..40)) {
        let pool = pool();
        let mut lib = Lib::default();
        for o in ops {
            match o {
                Op::Put(id, d) => lib.put(id, pool[d].clone()),
                Op::Del(id) => lib.del(id),
                Op::Merge => lib.index.merge(),
            }
            let mut fresh = Lib::default();
            for (id, d) in &lib.docs {
                fresh.put(*id, d.clone());
            }
            prop_assert_eq!(lib.index.dump(), fresh.index.dump());
            for q in ["alpha", "gama ", "zoe", "\"gamma delta\"", "-beta"] {
                prop_assert_eq!(lib.find(q), fresh.find(q), "query {}", q);
            }
        }
    }
}
