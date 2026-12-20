//! `GET /search`, `GET /search/facets`, `GET /api/performers` and the search
//! page's static files (plan step 7).
//!
//! `GET /api/performers` returns every performer in the library as
//! `{"values": [{"value", "count"}]}`, most common first. The metadata
//! editor fetches it once and suggests names client side.
//!
//! Everything is a GET so result pages can be bookmarked and the back
//! button works. Without JavaScript the form submits normally and the
//! "More results" link pages; `static/search.js` adds the date picker,
//! facet autocomplete and infinite scroll on top.

use std::{ops::Range, sync::Arc, time::Instant};

use axum::{
    Json, Router,
    extract::{RawQuery, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use maud::{Html, html};
use serde_json::json;

use crate::{
    beer,
    http::access::{Principal, Routes},
    index::{Cursor, Direction, SortBy},
    library::Kind,
    views,
};

use super::{
    analyze::truncate_chars,
    doc::{Field, RecordSource, SearchDoc},
    index::{Facet, Filters, Highlighter, Request},
    live::SearchService,
    query::{MAX_QUERY_CHARS, Query},
    sort,
};

/// Cards per page (plan: 60 per batch).
pub const PAGE_SIZE: usize = 60;
/// Values per facet the server accepts; more are ignored.
pub const MAX_FACET_VALUES: usize = 16;
/// Longest facet value or prefix looked at, in characters.
pub const MAX_VALUE_CHARS: usize = 256;
/// Suggestions per facet picker request.
pub const FACET_SUGGESTIONS: usize = 20;
/// Searches slower than this are logged as a warning.
const SLOW_MS: u128 = 250;

pub fn routes(search: Arc<SearchService>) -> Routes {
    let assets = Router::new()
        .route(
            "/static/search.js",
            get(|| asset(JS, include_str!("../../static/search.js"))),
        )
        .route(
            "/static/scroll.js",
            get(|| asset(JS, include_str!("../../static/scroll.js"))),
        )
        .route(
            "/static/search.css",
            get(|| asset(CSS, include_str!("../../static/search.css"))),
        )
        .route(
            "/static/vendor/air-datepicker/air-datepicker.js",
            get(|| {
                asset(
                    JS,
                    include_str!("../../static/vendor/air-datepicker/air-datepicker.js"),
                )
            }),
        )
        .route(
            "/static/vendor/air-datepicker/air-datepicker.css",
            get(|| {
                asset(
                    CSS,
                    include_str!("../../static/vendor/air-datepicker/air-datepicker.css"),
                )
            }),
        );
    Routes {
        pages: Router::new()
            .route("/search", get(search_page))
            .with_state(Arc::clone(&search)),
        api: Router::new()
            .route("/search/facets", get(facets))
            .route("/api/performers", get(performers))
            .with_state(search),
        public: assets,
        ..Routes::default()
    }
}

const JS: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";

async fn asset(mime: &'static str, body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, mime)], body).into_response()
}

/// The page's query string, parsed leniently: unknown keys and bad values
/// are ignored, never an error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    pub q: String,
    pub sort: SortBy,
    pub dir: Direction,
    pub kind: Option<Kind>,
    pub from: String,
    pub to: String,
    pub facets: Vec<(Facet, String)>,
    pub after: Option<String>,
    pub partial: bool,
    /// Facet picker requests only.
    pub field: Option<Facet>,
    pub prefix: String,
}

impl Params {
    pub fn parse(raw: Option<&str>) -> Params {
        let mut p = Params {
            q: String::new(),
            sort: SortBy::Relevance,
            dir: SortBy::Relevance.default_direction(),
            kind: None,
            from: String::new(),
            to: String::new(),
            facets: Vec::new(),
            after: None,
            partial: false,
            field: None,
            prefix: String::new(),
        };
        let mut dir = None;
        let clip = |v: &str| truncate_chars(v.trim(), MAX_VALUE_CHARS).to_owned();
        for (k, v) in form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
            match &*k {
                "q" if p.q.is_empty() => p.q = truncate_chars(&v, MAX_QUERY_CHARS).to_owned(),
                "sort" => p.sort = SortBy::parse(&v).unwrap_or(p.sort),
                "dir" => dir = Direction::parse(&v),
                "kind" => {
                    p.kind = match &*v {
                        "video" => Some(Kind::Video),
                        "photo" => Some(Kind::Photo),
                        _ => None,
                    }
                }
                "from" => p.from = truncate_chars(v.trim(), 32).to_owned(),
                "to" => p.to = truncate_chars(v.trim(), 32).to_owned(),
                "after" if v.len() <= 4096 => p.after = Some(v.into_owned()),
                "partial" => p.partial = v == "1",
                "field" => p.field = Facet::from_param(&v),
                "prefix" => p.prefix = clip(&v),
                key => {
                    if let Some(f) = Facet::from_param(key) {
                        let v = clip(&v);
                        let count = p.facets.iter().filter(|(g, _)| *g == f).count();
                        if !v.is_empty()
                            && count < MAX_FACET_VALUES
                            && !p.facets.iter().any(|(g, x)| *g == f && *x == v)
                        {
                            p.facets.push((f, v));
                        }
                    }
                }
            }
        }
        p.dir = dir.unwrap_or_else(|| p.sort.default_direction());
        p
    }

    pub fn filters(&self) -> Filters {
        Filters {
            kind: self.kind,
            facets: self.facets.clone(),
            ..Filters::default()
        }
        .with_dates(Some(&self.from), Some(&self.to))
    }

    fn has_filters(&self) -> bool {
        !self.filters().is_empty()
    }

    /// The query string for this search, optionally continuing after a cursor.
    pub fn to_query(&self, after: Option<&str>, with_filters: bool) -> String {
        let mut s = form_urlencoded::Serializer::new(String::new());
        s.append_pair("q", &self.q);
        s.append_pair("sort", self.sort.as_str());
        s.append_pair("dir", self.dir.as_str());
        if with_filters {
            if let Some(k) = self.kind {
                s.append_pair("kind", if k == Kind::Video { "video" } else { "photo" });
            }
            if !self.from.is_empty() {
                s.append_pair("from", &self.from);
            }
            if !self.to.is_empty() {
                s.append_pair("to", &self.to);
            }
            for (f, v) in &self.facets {
                s.append_pair(f.param(), v);
            }
        }
        if let Some(a) = after {
            s.append_pair("after", a);
        }
        s.finish()
    }
}

/// One page of results, rendered.
struct Results {
    total: usize,
    cards: Vec<Html>,
    next: Option<String>,
}

async fn search_page(
    State(search): State<Arc<SearchService>>,
    who: Principal,
    RawQuery(raw): RawQuery,
) -> Response {
    let sections = who.visible_sections();
    let params = Params::parse(raw.as_deref());
    let query = Query::parse(&params.q);
    // An empty query with no filters does nothing.
    let results = if query.is_empty() && !params.has_filters() {
        None
    } else {
        let p = params.clone();
        let Some(_slot) = search.slot().await else {
            return (StatusCode::SERVICE_UNAVAILABLE, views::not_found()).into_response();
        };
        let started = Instant::now();
        let (terms, chars) = (query.terms.len(), p.q.chars().count());
        let worker = Arc::clone(&search);
        let rendered =
            tokio::task::spawn_blocking(move || run(&worker, &p, &query, sections)).await;
        let elapsed_ms = started.elapsed().as_millis();
        match rendered {
            Ok(r) => {
                if elapsed_ms >= SLOW_MS {
                    tracing::warn!(chars, terms, hits = r.total, elapsed_ms, sort = ?params.sort, "slow search");
                } else {
                    tracing::debug!(
                        chars,
                        terms,
                        hits = r.total,
                        elapsed_ms,
                        partial = params.partial,
                        "search"
                    );
                }
                Some(r)
            }
            Err(error) => {
                tracing::error!(%error, chars, terms, "search failed");
                return (StatusCode::INTERNAL_SERVER_ERROR, views::not_found()).into_response();
            }
        }
    };
    if params.partial {
        return fragment(results.as_ref()).into_response();
    }
    page(&params, results.as_ref()).into_response()
}

/// One page of results; only files in `sections` (`None`: all) are found.
fn run(
    search: &SearchService,
    params: &Params,
    query: &Query,
    sections: Option<Vec<String>>,
) -> Results {
    let filters = Filters {
        sections,
        ..params.filters()
    };
    let after = params
        .after
        .as_deref()
        .and_then(|a| Cursor::decode(a, sort::order(params.sort, params.dir)).ok());
    let guard = search.read();
    let page = guard.index.search(
        &guard.source,
        &Request {
            query,
            filters: &filters,
            sort: params.sort,
            dir: params.dir,
            after: after.as_ref(),
            limit: PAGE_SIZE,
        },
    );
    let cards = page
        .items
        .iter()
        .filter_map(|(id, _)| {
            let rel = guard.source.rel(*id)?;
            Some(result_card(rel, &guard.source.doc(*id)?, &page.highlighter))
        })
        .collect();
    Results {
        total: page.total,
        cards,
        next: page
            .next
            .map(|c| format!("/search?{}", params.to_query(Some(&c.encode()), true))),
    }
}

/// `text` with the highlighted ranges in `<mark>`, all of it escaped.
/// Ranges that overlap, run backwards or split a character are skipped.
pub fn marked(text: &str, spans: &[Range<usize>]) -> Html {
    let mut parts: Vec<(&str, bool)> = Vec::new();
    let mut at = 0;
    for r in spans {
        if let (true, Some(before), Some(hit)) =
            (r.start >= at, text.get(at..r.start), text.get(r.clone()))
        {
            parts.push((before, false));
            parts.push((hit, true));
            at = r.end;
        }
    }
    parts.push((text.get(at..).unwrap_or_default(), false));
    html! {
        @for (s, hit) in parts {
            @if hit { mark { (s) } } @else { (s) }
        }
    }
}

fn result_card(rel: &str, doc: &SearchDoc<'_>, hl: &Highlighter) -> Html {
    let (field, name) = match doc.title.filter(|t| !t.trim().is_empty()) {
        Some(t) => (Field::Title, t),
        None => (Field::Filename, doc.filename),
    };
    let title = marked(name, &hl.spans(field, name));
    let chain: Vec<(Field, &str)> = doc
        .studios
        .iter()
        .map(|s| (Field::Studios, *s))
        .chain(doc.performers.first().map(|p| (Field::Performers, *p)))
        .chain(doc.collections.iter().map(|c| (Field::Collections, *c)))
        .collect();
    let sub = html! {
        (doc.kind.label())
        @for (i, (f, part)) in chain.iter().enumerate() {
            (if i == 0 { " · " } else { " › " })
            (marked(part, &hl.spans(*f, part)))
        }
        " · " (views::human(doc.size))
    };
    views::card_marked(
        &views::url("/view", rel),
        Some(rel),
        name,
        title,
        sub,
        doc.kind == Kind::Video,
    )
}

fn more_link(next: Option<&String>) -> Html {
    html! {
        @if let Some(href) = next {
            a.more.button.border data-next href=(href) { "More results" }
        }
    }
}

/// Cards plus the next sentinel, for infinite scroll.
fn fragment(results: Option<&Results>) -> Html {
    html! {
        @if let Some(r) = results {
            @for c in &r.cards { (c) }
            (more_link(r.next.as_ref()))
        }
    }
}

fn head() -> Html {
    html! {
        link rel="stylesheet" href="/static/vendor/air-datepicker/air-datepicker.css";
        link rel="stylesheet" href="/static/search.css";
        script defer src="/static/vendor/air-datepicker/air-datepicker.js" {}
        script type="module" src="/static/search.js" {}
    }
}

fn page(p: &Params, results: Option<&Results>) -> Html {
    let title = if p.q.is_empty() {
        "Search".to_owned()
    } else {
        format!("Search: {}", p.q)
    };
    views::search_page(
        &title,
        head(),
        html! {
            (form(p))
            @match results {
                None => p.empty { "Type something to search titles, names, studios, tags and descriptions, or pick filters." },
                Some(r) if r.total == 0 => p.empty { "Nothing matches." },
                Some(r) => {
                    p.resultcount { (r.total) @if r.total == 1 { " result" } @else { " results" } }
                    div.grid #results {
                        @for c in &r.cards { (c) }
                    }
                    (more_link(r.next.as_ref()))
                }
            }
        },
        &p.q,
    )
}

/// The Material Symbols icon in front of a facet picker.
fn facet_icon(f: Facet) -> &'static str {
    match f {
        Facet::Tag => "sell",
        Facet::Performer => "person",
        Facet::Studio => "business",
        Facet::Collection => "collections_bookmark",
    }
}

/// A picked facet value: the hidden input that submits it and an input chip
/// that removes it (`static/search.js` builds the same markup).
fn picked_chip(f: Facet, v: &str) -> Html {
    html! {
        li {
            input type="hidden" name=(f.param()) value=(v);
            button.chip.unpick type="button" aria-label=(format!("Remove {v}")) title=(format!("Remove {v}")) {
                span { (v) }
                (beer::icon("close"))
            }
        }
    }
}

/// A typed release date: a Beer outlined field with the accepted forms as
/// helper text. `static/search.js` marks it `.invalid` and fills the error
/// `output` when the value or the range is wrong.
fn date_field(id: &str, name: &str, label: &str, value: &str) -> Html {
    let help = format!("{id}-help");
    html! {
        div.field.label.border.small.date-field {
            input #(id) type="text" name=(name) value=(value) inputmode="numeric" placeholder=" "
                pattern="\\d{4}(-\\d{2}(-\\d{2})?)?" aria-describedby=(help);
            label for=(id) { (label) }
            output #(help) { "YYYY, YYYY-MM or YYYY-MM-DD" }
            output.invalid aria-live="polite" {}
        }
    }
}

fn form(p: &Params) -> Html {
    let kind = |k: Option<Kind>| p.kind == k;
    let kinds = [
        (None, "", "All"),
        (Some(Kind::Video), "video", "Videos"),
        (Some(Kind::Photo), "photo", "Photos"),
    ];
    html! {
        form.search #search action="/search" method="get" role="search" {
            // The query is typed in the header's search box; static/header.js
            // submits it through this form so sort and filters stay.
            input type="hidden" name="q" value=(p.q);
            nav.searchhead.wrap {
                h1.max { "Search" }
                div.field.label.border.small.suffix {
                    select #sort name="sort" data-autosubmit {
                        @for s in SortBy::ALL {
                            option value=(s.as_str()) selected[p.sort == s] { (s.label()) }
                        }
                    }
                    label for="sort" { "Sort by" }
                    (beer::icon("arrow_drop_down"))
                }
                div.field.label.border.small.suffix {
                    select #dir name="dir" data-autosubmit {
                        option value="desc" selected[p.dir == Direction::Desc] { "Descending" }
                        option value="asc" selected[p.dir == Direction::Asc] { "Ascending" }
                    }
                    label for="dir" { "Direction" }
                    (beer::icon("arrow_drop_down"))
                }
                noscript { button type="submit" { "Apply" } }
            }
            details.filters #filters open[p.has_filters()] {
                summary {
                    (beer::icon("tune"))
                    span.max { "Filters" }
                    i.expand aria-hidden="true" { "expand_more" }
                }
                fieldset.kind {
                    legend { "Kind" }
                    nav.group.connected {
                        @for (i, (k, value, label)) in kinds.iter().enumerate() {
                            @let round = match i { 0 => "left-round", 2 => "right-round", _ => "no-round" };
                            label.button.small class=(round) {
                                input.sr-only type="radio" name="kind" value=(value) checked[kind(*k)];
                                span { (label) }
                            }
                        }
                    }
                }
                fieldset.daterange {
                    legend { "Release date" }
                    nav.dates.wrap {
                        (date_field("date-from", "from", "From", &p.from))
                        (date_field("date-to", "to", "To", &p.to))
                    }
                    nav.group.connected.granularity role="radiogroup" aria-label="Pick by" {
                        button.small.left-round type="button" data-gran="days" { "Day" }
                        button.small.no-round type="button" data-gran="months" { "Month" }
                        button.small.right-round type="button" data-gran="years" { "Year" }
                    }
                    div #date-picker {}
                }
                fieldset.facets {
                    legend.sr-only { "Tags, performers, studios and collections" }
                    @for f in Facet::ALL {
                        @let id = format!("facet-{}", f.param());
                        div.facet data-field=(f.param()) data-param=(f.param()) {
                            // data-ui: the suggestions open by search.js
                            // (.active), not by Beer's focus rule.
                            div.field.label.border.small.prefix data-ui="" {
                                (beer::icon(facet_icon(f)))
                                input.facet-input #(id) type="text" autocomplete="off" role="combobox" placeholder=" "
                                    aria-expanded="false" aria-autocomplete="list" aria-controls=(format!("{id}-list"));
                                label for=(id) { (f.label()) }
                                menu.suggestions #(format!("{id}-list")) role="listbox" aria-label=(f.label()) {}
                            }
                            ul.picked aria-label=(format!("Picked {}", f.label().to_lowercase())) {
                                @for (g, v) in &p.facets {
                                    @if *g == f { (picked_chip(f, v)) }
                                }
                            }
                        }
                    }
                }
                nav.actions {
                    button type="submit" { (beer::icon("check")) span { "Apply" } }
                    a.button.transparent href=(format!("/search?{}", p.to_query(None, false))) { "Clear filters" }
                }
            }
        }
    }
}

async fn performers(State(search): State<Arc<SearchService>>, who: Principal) -> Response {
    let worker = Arc::clone(&search);
    let sections = who.visible_sections();
    let listed = tokio::task::spawn_blocking(move || {
        worker
            .read()
            .index
            .facet_values(Facet::Performer, sections.as_deref())
    })
    .await;
    match listed {
        Ok(listed) => {
            let values: Vec<_> = listed
                .into_iter()
                .map(|c| json!({ "value": c.value, "count": c.count }))
                .collect();
            (
                // Names change as files are edited; let the browser revalidate.
                [(header::CACHE_CONTROL, "no-cache")],
                Json(json!({ "values": values })),
            )
                .into_response()
        }
        Err(error) => {
            tracing::error!(%error, "listing performers failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "values": [] })),
            )
                .into_response()
        }
    }
}

async fn facets(
    State(search): State<Arc<SearchService>>,
    who: Principal,
    RawQuery(raw): RawQuery,
) -> Response {
    let sections = who.visible_sections();
    let params = Params::parse(raw.as_deref());
    let Some(field) = params.field else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "values": [] }))).into_response();
    };
    let Some(_slot) = search.slot().await else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "values": [] })),
        )
            .into_response();
    };
    let started = Instant::now();
    let worker = Arc::clone(&search);
    let counted = tokio::task::spawn_blocking(move || {
        let guard = worker.read();
        guard.index.facet_counts(
            &guard.source,
            field,
            &Query::parse(&params.q),
            &Filters {
                sections,
                ..params.filters()
            },
            &params.prefix,
            FACET_SUGGESTIONS,
        )
    })
    .await;
    let elapsed_ms = started.elapsed().as_millis();
    let counted = match counted {
        Ok(c) => c,
        Err(error) => {
            tracing::error!(%error, facet = field.param(), "facet counts failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "values": [] })),
            )
                .into_response();
        }
    };
    if elapsed_ms >= SLOW_MS {
        tracing::warn!(
            facet = field.param(),
            values = counted.len(),
            elapsed_ms,
            "slow facet counts"
        );
    } else {
        tracing::trace!(
            facet = field.param(),
            values = counted.len(),
            elapsed_ms,
            "facet counts"
        );
    }
    let values: Vec<_> = counted
        .into_iter()
        .map(|c| json!({ "value": c.value, "count": c.count }))
        .collect();
    Json(json!({ "values": values })).into_response()
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
