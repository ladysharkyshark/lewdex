//! `GET /search`, `GET /search/facets`, `GET /api/performers` and the search
//! page's static files (plan step 7).
//!
//! `GET /api/performers` returns every performer in the library as
//! `{"values": [{"value", "count"}]}`, most common first. The metadata
//! editor fetches it once and suggests names client side.
//!
//! Everything is a GET so result pages can be bookmarked and the back
//! button works. Without JavaScript the form submits normally and the
//! "Load more" link pages; `static/search.js` adds the date picker,
//! facet autocomplete and infinite scroll on top.

use std::{
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{RawQuery, State},
    http::header,
    response::{IntoResponse, Response},
    routing::get,
};
use maud::{Html, html};
use serde_json::json;
use time::{
    Date, OffsetDateTime, Time,
    format_description::well_known::{Iso8601, Rfc3339},
};

use crate::{
    beer,
    http::{
        access::{Principal, Routes},
        assets,
        reply::{AppError, blocking},
    },
    index::{BadCursor, Cursor, Direction, FileId, SortBy},
    library::Kind,
    userdata::http::UserData,
    views::{self, Mark, controls},
};

use super::{
    analyze::truncate_chars,
    doc::{Field, RecordSource, SearchDoc},
    index::{Facet, Filters, Highlighter, Request},
    live::{LiveSource, SearchService},
    query::{MAX_QUERY_CHARS, Query},
    sort,
};

/// Values per facet the server accepts; more are ignored.
pub const MAX_FACET_VALUES: usize = 16;
/// Longest facet value or prefix looked at, in characters.
pub const MAX_VALUE_CHARS: usize = 256;
/// Suggestions per facet picker request.
pub const FACET_SUGGESTIONS: usize = 20;
/// Searches slower than this are logged as a warning.
const SLOW_MS: u128 = 250;

pub fn routes(search: Arc<SearchService>, data: Arc<UserData>) -> Routes {
    Routes {
        pages: Router::new()
            .route("/search", get(search_page))
            .with_state((Arc::clone(&search), data)),
        api: Router::new()
            .route("/search/facets", get(facets))
            .route("/api/performers", get(performers))
            .route("/api/v1/facets", get(facets))
            .route("/api/v1/performers", get(performers))
            .with_state(search),
        ..Routes::default()
    }
}

/// The page's query string, parsed leniently: unknown keys and bad values
/// are ignored, never an error. For duration, height and date added,
/// [`Params::bad`] says so, as an app would rather know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Params {
    pub q: String,
    pub sort: SortBy,
    pub dir: Direction,
    pub kind: Option<Kind>,
    pub from: String,
    pub to: String,
    pub facets: Vec<(Facet, String)>,
    pub min_duration: Option<Duration>,
    pub max_duration: Option<Duration>,
    pub min_height: Option<u32>,
    pub added_since: Option<OffsetDateTime>,
    /// What is wrong with a value of the four above, for the API to refuse.
    pub bad: Option<&'static str>,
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
            min_duration: None,
            max_duration: None,
            min_height: None,
            added_since: None,
            bad: None,
            after: None,
            partial: false,
            field: None,
            prefix: String::new(),
        };
        let mut dir = None;
        let clip = |v: &str| truncate_chars(v.trim(), MAX_VALUE_CHARS).to_owned();
        let secs = |v: &str| Duration::try_from_secs_f64(v.parse().ok()?).ok();
        for (k, v) in form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
            match &*k {
                "q" if p.q.is_empty() => p.q = truncate_chars(&v, MAX_QUERY_CHARS).to_owned(),
                "sort" => p.sort = v.parse().unwrap_or(p.sort),
                "dir" => dir = v.parse().ok(),
                "kind" => p.kind = v.parse().ok(),
                "from" => p.from = truncate_chars(v.trim(), 32).to_owned(),
                "to" => p.to = truncate_chars(v.trim(), 32).to_owned(),
                // A field of the panel left empty.
                "min_duration" | "max_duration" | "min_height" | "added_since" if v.is_empty() => {}
                "min_duration" => {
                    p.min_duration = secs(&v);
                    if p.min_duration.is_none() {
                        p.bad = Some("min_duration must be a number of seconds");
                    }
                }
                "max_duration" => {
                    p.max_duration = secs(&v);
                    if p.max_duration.is_none() {
                        p.bad = Some("max_duration must be a number of seconds");
                    }
                }
                "min_height" => {
                    p.min_height = v.parse().ok();
                    if p.min_height.is_none() {
                        p.bad = Some("min_height must be a number of pixels");
                    }
                }
                "added_since" => {
                    p.added_since = OffsetDateTime::parse(&v, &Rfc3339)
                        .or_else(|_| {
                            Date::parse(&v, &Iso8601::DATE)
                                .map(|d| d.with_time(Time::MIDNIGHT).assume_utc())
                        })
                        .ok();
                    if p.added_since.is_none() {
                        p.bad = Some("added_since must be YYYY-MM-DD or an RFC 3339 time");
                    }
                }
                "after" if v.len() <= 4096 => p.after = Some(v.into_owned()),
                "partial" => p.partial = v == "1",
                "field" => p.field = v.parse().ok(),
                "prefix" => p.prefix = clip(&v),
                key => {
                    if let Ok(f) = key.parse::<Facet>() {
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
            min_duration: self.min_duration,
            max_duration: self.max_duration,
            min_height: self.min_height,
            // Nanoseconds in an i64 end in 1677 and 2262.
            added_since: self.added_since.map(|t| {
                let ns = t.unix_timestamp_nanos();
                i64::try_from(ns).unwrap_or(if ns < 0 { i64::MIN } else { i64::MAX })
            }),
            ..Filters::default()
        }
        .with_dates(Some(&self.from), Some(&self.to))
    }

    /// Where the page asked for starts, if it isn't the first.
    pub fn cursor(&self) -> Option<Result<Cursor, BadCursor>> {
        let after = self.after.as_deref()?;
        Some(Cursor::decode(after, sort::order(self.sort, self.dir)))
    }

    fn has_filters(&self) -> bool {
        !self.filters().is_empty()
    }

    /// The query string for this search, optionally continuing after a cursor.
    pub fn to_query(&self, after: Option<&str>, with_filters: bool) -> String {
        let mut s = form_urlencoded::Serializer::new(String::new());
        s.append_pair("q", &self.q);
        s.append_pair("sort", self.sort.into());
        s.append_pair("dir", self.dir.into());
        if with_filters {
            if let Some(k) = self.kind {
                s.append_pair("kind", k.into());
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
            if let Some(d) = self.min_duration {
                s.append_pair("min_duration", &d.as_secs_f64().to_string());
            }
            if let Some(d) = self.max_duration {
                s.append_pair("max_duration", &d.as_secs_f64().to_string());
            }
            if let Some(h) = self.min_height {
                s.append_pair("min_height", &h.to_string());
            }
            if let Some(t) = self.added_since.and_then(|t| t.format(&Rfc3339).ok()) {
                s.append_pair("added_since", &t);
            }
        }
        if let Some(a) = after {
            s.append_pair("after", a);
        }
        s.finish()
    }
}

/// One page of results, each as `find`'s caller wants it.
#[derive(Debug)]
pub struct Results<T> {
    /// Matches in total, across all pages.
    pub total: usize,
    pub items: Vec<T>,
    /// `after` for the next page.
    pub next: Option<String>,
}

impl<T> Default for Results<T> {
    fn default() -> Self {
        Results {
            total: 0,
            items: Vec::new(),
            next: None,
        }
    }
}

async fn search_page(
    State((search, data)): State<(Arc<SearchService>, Arc<UserData>)>,
    who: Principal,
    RawQuery(raw): RawQuery,
) -> Result<Response, AppError> {
    let params = Params::parse(raw.as_deref());
    let viewer = who.clone();
    let history = blocking(move || data.history_of(&viewer)).await?;
    let results = find(&search, &params, &who, move |source, id, highlighter| {
        let doc = source.doc(id)?;
        let mark = Mark::of(doc.kind, source.content_id(id), &history);
        Some(result_card(source.rel(id)?, &doc, mark, highlighter))
    })
    .await?
    .map(|r| Results {
        next: r
            .next
            .map(|c| format!("/search?{}", params.to_query(Some(&c), true))),
        ..r
    });
    if params.partial {
        return Ok(fragment(results.as_ref()).into_response());
    }
    Ok(page(&params, results.as_ref()).into_response())
}

/// One page of the files matching `params` that `who` may see, each made
/// into an `item` while the index is held. An empty query with no filters
/// does nothing: `None`. A bad cursor starts over.
pub async fn find<T: Send + 'static>(
    search: &Arc<SearchService>,
    params: &Params,
    who: &Principal,
    item: impl Fn(&LiveSource, FileId, &Highlighter) -> Option<T> + Send + 'static,
) -> Result<Option<Results<T>>, AppError> {
    let query = Query::parse(&params.q);
    if query.is_empty() && !params.has_filters() {
        return Ok(None);
    }
    let Some(_slot) = search.slot().await else {
        return Err(AppError::unavailable(
            "too many searches at once; try again",
        ));
    };
    let started = Instant::now();
    let (terms, chars) = (query.terms.len(), params.q.chars().count());
    let filters = Filters {
        sections: who.visible_sections(),
        ..params.filters()
    };
    let after = params.cursor().and_then(Result::ok);
    let (sort, dir) = (params.sort, params.dir);
    let worker = Arc::clone(search);
    let r = blocking(move || {
        let guard = worker.read();
        let page = guard.index.search(
            &guard.source,
            &Request {
                query: &query,
                filters: &filters,
                sort,
                dir,
                after: after.as_ref(),
                limit: views::PAGE_SIZE,
            },
        );
        Results {
            total: page.total,
            items: page
                .items
                .iter()
                .filter_map(|(id, _)| item(&guard.source, *id, &page.highlighter))
                .collect(),
            next: page.next.map(|c| c.encode()),
        }
    })
    .await?;
    let elapsed_ms = started.elapsed().as_millis();
    if elapsed_ms >= SLOW_MS {
        tracing::warn!(
            chars,
            terms,
            hits = r.total,
            elapsed_ms,
            ?sort,
            "slow search"
        );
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
    Ok(Some(r))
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

fn result_card(rel: &str, doc: &SearchDoc<'_>, mark: Mark, hl: &Highlighter) -> Html {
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
        " · " (views::fmt::bytes(doc.size))
    };
    views::card_marked(
        &views::url("/view", rel),
        Some(rel),
        doc.shape,
        name,
        title,
        sub,
        mark,
    )
}

fn more_link(next: Option<&String>) -> Html {
    html! {
        @if let Some(href) = next { (controls::load_more(href)) }
    }
}

/// Cards plus the next sentinel, for infinite scroll.
fn fragment(results: Option<&Results<Html>>) -> Html {
    html! {
        @if let Some(r) = results {
            @for c in &r.items { (c) }
            (more_link(r.next.as_ref()))
        }
    }
}

fn head() -> Html {
    html! {
        link rel="stylesheet" href=(assets::url("vendor/air-datepicker/air-datepicker.css"));
        link rel="stylesheet" href=(assets::url("search.css"));
        script defer src=(assets::url("vendor/air-datepicker/air-datepicker.js")) {}
        script type="module" src=(assets::url("search.js")) {}
    }
}

fn page(p: &Params, results: Option<&Results<Html>>) -> Html {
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
                        @for c in &r.items { (c) }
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

/// A typed date: a Beer outlined field with the accepted forms (`pattern`) as
/// helper text (`forms`). `static/search.js` marks it `.invalid` and fills the error
/// `output` when the value or the range is wrong.
fn date_field(id: &str, name: &str, label: &str, value: &str, pattern: &str, forms: &str) -> Html {
    let help = format!("{id}-help");
    html! {
        div.field.label.border.small.date-field {
            input #(id) type="text" name=(name) value=(value) inputmode="numeric" placeholder=" "
                pattern=(pattern) aria-describedby=(help);
            label for=(id) { (label) }
            output #(help) { (forms) }
            output.invalid aria-live="polite" {}
        }
    }
}

/// A select of one of the panel's limits: `choices` are values and labels,
/// after "Any". A `current` value that isn't among them (another frontend's
/// link) is offered as well, as `shown`.
fn limit_select(
    id: &str,
    name: &str,
    label: &str,
    choices: &[(&str, &str)],
    current: Option<String>,
    shown: &str,
) -> Html {
    let current = current.unwrap_or_default();
    let known = current.is_empty() || choices.iter().any(|(v, _)| *v == current);
    let options = std::iter::once(("", "Any"))
        .chain(choices.iter().copied())
        .chain((!known).then_some((current.as_str(), shown)))
        .map(|(value, text)| (value, text, value == current));
    controls::select(id, name, label, options)
}

/// Durations the panel offers, in seconds.
const DURATIONS: [(&str, &str); 7] = [
    ("60", "1 minute"),
    ("300", "5 minutes"),
    ("600", "10 minutes"),
    ("1200", "20 minutes"),
    ("1800", "30 minutes"),
    ("3600", "1 hour"),
    ("7200", "2 hours"),
];

/// Resolutions the panel offers, by the shorter side in pixels.
const HEIGHTS: [(&str, &str); 5] = [
    ("480", "480p"),
    ("720", "720p"),
    ("1080", "1080p"),
    ("1440", "1440p"),
    ("2160", "4K"),
];

/// The duration, resolution and date added filters.
fn limits(p: &Params) -> Html {
    let duration = |id: &str, name: &str, label: &str, d: Option<Duration>| {
        let secs = d.map(|d| d.as_secs_f64());
        limit_select(
            id,
            name,
            label,
            &DURATIONS,
            secs.map(|s| s.to_string()),
            &views::fmt::duration_hms(secs.unwrap_or_default()),
        )
    };
    let height = p.min_height.map(|h| h.to_string());
    let added = p.added_since.map(|t| {
        if t.time() == Time::MIDNIGHT && t.offset().is_utc() {
            t.date().to_string()
        } else {
            t.format(&Rfc3339).unwrap_or_default()
        }
    });
    html! {
        fieldset.limits {
            legend { "Duration, resolution and date added" }
            div.row {
                (duration("min-duration", "min_duration", "Duration from", p.min_duration))
                (duration("max-duration", "max_duration", "Duration to", p.max_duration))
                (limit_select("min-height", "min_height", "Resolution from", &HEIGHTS, height.clone(),
                    &format!("{}p", height.as_deref().unwrap_or_default())))
                (date_field("date-added", "added_since", "Added since", added.as_deref().unwrap_or_default(),
                    "\\d{4}-\\d{2}-\\d{2}(T.+)?", "YYYY-MM-DD"))
            }
        }
    }
}

fn form(p: &Params) -> Html {
    let released = |id: &str, name: &str, label: &str, value: &str| {
        let pattern = "\\d{4}(-\\d{2}(-\\d{2})?)?";
        date_field(
            id,
            name,
            label,
            value,
            pattern,
            "YYYY, YYYY-MM or YYYY-MM-DD",
        )
    };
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
                (controls::sort_select("sort", &SortBy::ALL, p.sort))
                (controls::direction_select("dir", p.dir))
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
                (limits(p))
                fieldset.daterange {
                    legend { "Release date" }
                    nav.dates.wrap {
                        (released("date-from", "from", "From", &p.from))
                        (released("date-to", "to", "To", &p.to))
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

async fn performers(
    State(search): State<Arc<SearchService>>,
    who: Principal,
) -> Result<Response, AppError> {
    let worker = Arc::clone(&search);
    let sections = who.visible_sections();
    let listed = blocking(move || {
        worker
            .read()
            .index
            .facet_values(Facet::Performer, sections.as_deref())
    })
    .await?;
    Ok((
        // Names change as files are edited; let the browser revalidate.
        [(header::CACHE_CONTROL, "no-cache")],
        Json(json!({ "values": listed })),
    )
        .into_response())
}

async fn facets(
    State(search): State<Arc<SearchService>>,
    who: Principal,
    RawQuery(raw): RawQuery,
) -> Result<Response, AppError> {
    let sections = who.visible_sections();
    let params = Params::parse(raw.as_deref());
    let Some(field) = params.field else {
        return Err(AppError::bad_request("which field?"));
    };
    if let Some(bad) = params.bad {
        return Err(AppError::bad_request(bad));
    }
    let Some(_slot) = search.slot().await else {
        return Err(AppError::unavailable(
            "too many searches at once; try again",
        ));
    };
    let started = Instant::now();
    let worker = Arc::clone(&search);
    let counted = blocking(move || {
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
    .await?;
    let elapsed_ms = started.elapsed().as_millis();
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
    Ok(Json(json!({ "values": counted })).into_response())
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
