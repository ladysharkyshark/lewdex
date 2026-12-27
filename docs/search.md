# Search

[`src/search`](../src/search/mod.rs) is a small search engine written for
this library: an inverted index over folded terms, an `fst` dictionary with
typo and prefix matching, BM25F-style scoring, and the same cursor paging as
folder listings. It holds IDs, folded terms and facet labels only; any text it
needs (for phrases, sorting, highlighting) it reads from the file table
through a `RecordSource`, so tests feed it plain structs.

```mermaid
flowchart TD
    box["Query box"] -- parse --> query["Query<br/>words, phrases, -exclusions"]
    query -- "expand each word" --> expand["Dictionary terms<br/>exact · prefix · 1–2 typos"]
    dict[("fst dictionary<br/>+ delta")] -.-> expand
    panel["Panel filters<br/>kind, dates, facets"] --> allowed["Allowed IDs<br/>(and visible sections)"]
    expand --> postings["Postings (id, field mask)<br/>AND across words,<br/>OR across expansions"]
    allowed --> postings
    postings --> score["BM25F-lite<br/>+ nucleo bonus"]
    score --> order["Catalogue order<br/>relevance or a sort"]
    order --> page["Page + cursor"] --> hl["Highlight"]
```

## Text

[`src/text`](../src/text/mod.rs) wraps ICU4X with compiled data, shared by
search and sorting so they agree:

* `TextFold`: full case folding, canonical decomposition, non-spacing marks
  dropped. `Émilie` and `emilie` are the same term.
* `SortKey`: a collation key for natural, case- and accent-aware order
  (`file 2` before `file 10`), used by listings too.
* `WordTokenizer` for prose, and `FilenameTokenizer` for release-style file
  names (`Studio_Name.2024.01.02.Jane-Doe.1080p.mp4`): split at ASCII
  punctuation, with extensions, resolutions, codecs and rip sources dropped.

[`analyze.rs`](../src/search/analyze.rs) turns text into terms the same way
for indexing, querying and highlighting. Words with apostrophes are also
indexed in pieces (`don't` → `don`), so the bare word finds them.

## Fields and facets

A file is indexed in seven fields: title, performers, studios, collections,
tags, file name and description, each a bit in a posting's field mask.
Studios, collections and an amateur section's performer come from the path,
never from tags.

The panel filters by kind, a release date range (a year, a month or a day)
and four **facets**: tags, performers, studios and collections. Facet values
are matched after folding. `/search/facets` returns the values of one facet
that start with what is typed, with how many of the current results have
each, for the panel's autocomplete.
The [API](api.md) can also filter by duration, height and date added, and
sort by duration; the panel doesn't offer these.
The search is always limited to the sections the searcher may see.

## The query

[`query.rs`](../src/search/query.rs) understands plain words (all required),
`"quoted phrases"` (exact, no typos) and `-negation` (of a word or a phrase).
There is no field syntax: filters come only from the panel.

Each word is expanded against the dictionary
([`matcher.rs`](../src/search/matcher.rs)):

| Match | Quality | When |
|---|---|---|
| Exact | 1.0 | Always |
| Prefix | 0.8 | The last word, unless a space follows it (it's still being typed) |
| One edit | 0.6 | Words of 3 to 5 characters |
| Two edits | 0.4 | Words of 6 characters or more |

Edit distances follow Elasticsearch's `AUTO`, count characters (not bytes),
and treat a transposition as one edit. Numbers and stop words never get typo
matches. One word expands to at most 512 terms.

## Scoring

[`score.rs`](../src/search/score.rs): each matched term scores
`idf × field weight × match quality`, taking the best field the term occurs
in (BM25F-lite). There is no length normalisation: titles and names are
short, and a long description shouldn't drown them out. Then
[nucleo](https://github.com/helix-editor/nucleo) re-scores the best 500 hits
against the query as typed, over their short fields, and adds a bonus of up to
a quarter of the best token score. When no word matches as a word at all,
nucleo alone scores the files as a fuzzy fallback.

## The index and the dictionary

[`index.rs`](../src/search/index.rs) maps each term to postings of
`(id, field mask)`, plus facet value sets and per-file filter data.
[`dict.rs`](../src/search/dict.rs): the dictionary is an immutable `fst` built
at the last merge, plus a small mutable delta for terms seen since. Lookups
and automaton searches check both, and once the delta holds 4096 terms it is
merged into a new `fst`.

[`live.rs`](../src/search/live.rs) keeps the index in step by following the
catalogue's change feed, so a new file, an edit or a finished metadata read
shows up in search as soon as the catalogue has it. It shows in the status
panel as `search-index` while it catches up.

## Results and paging

Results use the catalogue's `Position` and `Cursor`
([`sort.rs`](../src/search/sort.rs)): every result has a key plus its file ID,
which gives a total order, so "everything after this position" pages without
gaps or repeats while the library changes. The order is relevance, duration,
or any of the sorts folder listings offer.

## HTTP

[`http.rs`](../src/search/http.rs): `GET /search`, `GET /search/facets` and
`GET /api/performers` (every performer with a count, for the editor's
suggestions). Everything is a `GET`, so result pages can be bookmarked and
the back button works. Without JavaScript the form submits and "Load more"
pages; `static/search.js` adds the date picker, facet autocomplete and
infinite scroll. Searches slower than 250 ms are logged.

## Tests

[`tests.rs`](../src/search/tests.rs) has unit tests, ranking goldens
([insta](https://insta.rs) snapshots in `src/search/snapshots/`), and a
proptest model test that checks an index updated change by change against one
rebuilt from scratch. After changing ranking on purpose, review the new
snapshots with `cargo insta review`.
