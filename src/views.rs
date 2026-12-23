//! HTML templates (maud). Every dynamic value goes through maud's escaping;
//! URLs are built with `url()` so names containing spaces, `#`, `?` etc. survive.

pub mod controls;
pub mod fmt;

use std::collections::HashMap;

use maud::{DOCTYPE, Html, html};

use self::fmt::{bit_rate, channels, duration_hms, trim_num};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use crate::beer;
use crate::http::{access::Principal, assets};
use crate::index::{self, FolderPlacement, Order, Page, SortBy};
use crate::library::{CardThumb, FileEntry, Kind};
use crate::mediaid::MediaId;
use crate::meta::{
    derived::PathAttrs,
    model::{CoverInfo, Field, FileInfo, Metadata, Picture, Snapshot, StreamInfo, StreamKind},
};
use crate::recommend::Reasons;
use crate::sections::defs::{self, Type};
use crate::userdata::history::Watch;

/// Characters left unescaped inside a URL path segment.
pub const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// `prefix/seg1/seg2` with every segment percent-encoded.
pub fn url(prefix: &str, rel: &str) -> String {
    let mut out = String::from(prefix);
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        out.push('/');
        out.extend(utf8_percent_encode(seg, SEGMENT));
    }
    out
}

/// A section's name from its `section.toml`, else its folder name.
fn section_label(dir: &str) -> &str {
    defs::defs().get(dir).map_or(dir, |s| &s.name)
}

tokio::task_local! {
    /// Who a page is rendered for: what the header shows. Set for the whole
    /// request by [`crate::http::access::principal`]; a page rendered
    /// outside one (tests) is rendered for a stranger.
    pub static VIEWER: Principal;
}

fn viewer() -> Principal {
    VIEWER.try_with(Clone::clone).unwrap_or_default()
}

tokio::task_local! {
    /// Whether card grids are laid out as masonry (#189): each card keeps
    /// its picture's shape. From the `layout` cookie, set for the whole
    /// request by [`crate::http::access::principal`]; otherwise the grid of
    /// 16:9 cards.
    pub static MASONRY: bool;
}

/// The grid/masonry switch (#189): a form that sets the `layout` cookie and
/// comes back to `back`, so it needs no JS.
fn layout_toggle(back: &str) -> Html {
    let masonry = MASONRY.try_with(|m| *m).unwrap_or(false);
    let choices = [
        ("grid", "grid_view", "Grid", !masonry, "left-round"),
        ("masonry", "dashboard", "Masonry", masonry, "right-round"),
    ];
    html! {
        form.layout method="post" action="/layout" {
            input type="hidden" name="back" value=(back);
            nav.group.connected {
                @for (value, icon, label, on, round) in choices {
                    button.border.small.(round).active[on] type="submit" name="layout" value=(value)
                        title=(label) aria-label=(label) aria-pressed=(on) {
                        (beer::icon(icon))
                    }
                }
            }
        }
    }
}

/// The menu bar's icon for a section, from its `section.toml`.
fn section_icon(dir: &str) -> &str {
    defs::defs().get(dir).map_or("folder", |s| &s.icon)
}

/// The header icon and its popover (Beer CSS: an icon button, a `dialog`
/// shown as a popover, a `list` of tasks with `progress` bars).
/// `static/status.js` fills the list from `/api/status/events` and sets
/// `aria-busy` on the button while a task runs, which shows the ring around
/// the icon; without the script the popover says so.
fn status_panel() -> Html {
    html! {
        button #status-button .circle.transparent.status-button type="button" popovertarget="status-panel"
            aria-label="Background tasks" title="Background tasks" aria-busy="false" {
            (beer::icon("monitor_heart"))
            progress.circle aria-hidden="true" {}
        }
        dialog #status-panel .status-panel popover aria-labelledby="status-title" {
            h2 #status-title .h6 { "Background tasks" }
            ul #status-list .list.border { li.status-empty { "Loading…" } }
        }
        script type="module" src=(assets::url("status.js")) {}
    }
}

/// The menu bar (Beer CSS: a fixed `header` around a `nav`): brand and
/// section icons on the left, the search field in the middle, the task icon
/// and the account menu on the right. On narrow screens the search field
/// folds into an icon (`static/header.js` opens it over the bar).
fn top_bar(who: &Principal, query: Option<&str>) -> Html {
    let browses = !who.identity().is_stranger();
    // On the search page the field holds the query (and is the page's own
    // search box), so phones show it open.
    html! {
        header.fixed.surface-container.searching[query.is_some()] #top {
            nav.topbar {
                div.top-start {
                    a.brand href="/" { img src=(assets::url("logo.svg")) alt="" width="32" height="32"; "Lewdex" }
                    @if browses {
                        @for section in who.sections() {
                            @let label = section_label(section);
                            a.button.circle.transparent href=(url("", section)) title=(label) aria-label=(label) { (beer::icon(section_icon(section))) }
                        }
                    }
                }
                @if browses {
                    form.headsearch #headsearch action="/search" method="get" role="search" {
                        button.circle.transparent.search-close type="button" title="Close search" aria-label="Close search" data-search-close {
                            (beer::icon("arrow_back"))
                        }
                        div.field.round.fill.small.prefix.max {
                            (beer::icon("search"))
                            input type="search" name="q" maxlength="256" placeholder="Search" aria-label="Search"
                                value=[query] autocomplete="off" autofocus[query == Some("")];
                        }
                        button.sr-only type="submit" { "Search" }
                    }
                }
                div.top-end {
                    @if browses {
                        button.circle.transparent.search-open type="button" title="Search" aria-label="Search"
                            aria-controls="headsearch" aria-expanded="false" data-search-open {
                            (beer::icon("search"))
                        }
                    }
                    @if who.identity().is_admin() { (status_panel()) }
                    @if who.identity().is_user() { (account_menu(who)) }
                }
            }
        }
    }
}

/// Everything about the account, behind one icon: the user's own lists,
/// the admin pages and logging out. A Beer `menu`, opened as a popover so
/// it works on a tap in every browser (Safari doesn't focus a tapped
/// button, which Beer's `:focus-within` menus rely on) and closes on Escape
/// or a click outside.
fn account_menu(who: &Principal) -> Html {
    let name = who.name().unwrap_or("Account");
    html! {
        button.circle.transparent.account-button type="button" popovertarget="account-menu"
            aria-label="Account menu" title=(name) {
            (beer::icon("account_circle"))
        }
        menu #account-menu .account-menu.no-wrap popover {
            li.menu-head {
                i.extra aria-hidden="true" { "account_circle" }
                div {
                    div.bold { (name) }
                    div.small-text { @if who.identity().is_admin() { "Admin" } @else { "User" } }
                }
            }
            li.divider-item { hr; }
            li { a href="/liked" { (beer::icon("thumb_up")) span { "Liked videos" } } }
            li { a href="/me/log" { (beer::icon("water_drop")) span { "My log" } } }
            li { a href="/me/history" { (beer::icon("history")) span { "History" } } }
            li { a href="/account" { (beer::icon("manage_accounts")) span { "Account" } } }
            @if who.identity().is_admin() {
                li.divider-item { hr; }
                li { a href="/admin/sections" { (beer::icon("view_list")) span { "Sections" } } }
                li { a href="/admin/users" { (beer::icon("group")) span { "Accounts" } } }
                li { a href="/admin/passes" { (beer::icon("confirmation_number")) span { "Guest passes" } } }
                li { a href="/admin/trash" { (beer::icon("delete")) span { "Trash" } } }
            }
            li.divider-item { hr; }
            li {
                form.logout method="post" action="/logout" {
                    button.transparent type="submit" { (beer::icon("logout")) span { "Log out" } }
                }
            }
        }
    }
}

pub fn page(title: &str, body: Html) -> Html {
    page_with(title, html! {}, body)
}

/// [`page`] with extra `<head>` content (stylesheets, scripts).
pub fn page_with(title: &str, head: Html, body: Html) -> Html {
    page_full(title, head, body, None)
}

/// The search page: [`page_with`] whose header search box holds `query`.
pub fn search_page(title: &str, head: Html, body: Html, query: &str) -> Html {
    page_full(title, head, body, Some(query))
}

fn page_full(title: &str, head: Html, body: Html, query: Option<&str>) -> Html {
    let who = viewer();
    let masonry = MASONRY.try_with(|m| *m).unwrap_or(false);
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                // Standard adult-content label so parental-control software can filter the site.
                meta name="rating" content="RTA-5042-1996-1400-1577-RTA";
                title { (title) " · Lewdex" }
                link rel="icon" type="image/svg+xml" href=(assets::url("logo.svg"));
                link rel="stylesheet" href=(beer::CSS_URL);
                link rel="stylesheet" href=(assets::url("style.css"));
                script type="module" src=(assets::url("preview.js")) {}
                @if masonry { script type="module" src=(assets::url("masonry.js")) {} }
                @if !who.identity().is_stranger() { script type="module" src=(assets::url("header.js")) {} }
                (head)
            }
            body class=[masonry.then_some("masonry")] {
                (top_bar(&who, query))
                main { (body) }
                (footer())
            }
        }
    }
}

const REPO: &str = "https://github.com/ladysharkyshark/lewdex";

/// "Lewdex 0.1.0 · 697f028" (#182). A release build (the flake's
/// `release-image`, which the release workflow publishes only from tag
/// `v<version>`) links to the release; any other build with a known commit
/// links to that commit, also when dirty.
fn footer() -> Html {
    const VERSION: &str = env!("CARGO_PKG_VERSION");
    let commit = option_env!("LEWDEX_COMMIT");
    let link = if option_env!("LEWDEX_RELEASE").is_some() {
        Some(format!("{REPO}/releases/tag/v{VERSION}"))
    } else {
        commit.map(|c| format!("{REPO}/commit/{}", c.trim_end_matches("-dirty")))
    };
    let label = html! {
        "Lewdex " (VERSION)
        @if let Some(c) = commit {
            " · " (c.get(..7).unwrap_or(c)) @if c.ends_with("-dirty") { "-dirty" }
        }
    };
    html! {
        footer.version {
            @if let Some(href) = link { a href=(href) rel="noreferrer" { (label) } } @else { (label) }
        }
    }
}

/// The page that hands a user a signed link to one file.
pub fn share(rel: &str, name: &str, link: &str, days: u64) -> Html {
    let parent = rel.rsplit_once('/').map_or("", |(p, _)| p);
    page_with(
        &format!("Share {name}"),
        html! { script type="module" src=(assets::url("share.js")) {} },
        html! {
            (crumbs(parent, Some(name)))
            section.share {
                h1 { "Share " (name) }
                p {
                    "Anyone with this link can watch or view this file without logging in, for "
                    (days) @if days == 1 { " day" } @else { " days" }
                    ". It stops working sooner if you revoke your shared links, log out everywhere or change your password, if your account is removed, or if the file's section is hidden from you. It doesn't allow downloading the rest of the library."
                }
                p.wrapany { a.link href=(link) rel="noreferrer" { (link) } }
                nav.share-actions {
                    button type="button" data-copy=(link) hidden { (beer::icon("content_copy")) span { "Copy link" } }
                    a.button.border href=(url("/view", rel)) { (beer::icon("arrow_back")) span { "Back" } }
                }
            }
        },
    )
}

/// The page for a request that failed some other way than 404.
pub fn error_page(message: &str) -> Html {
    page(
        "Something went wrong",
        html! {
            h1 { "Something went wrong" }
            p.empty { (message) " " a href="/" { "Back to the start." } }
        },
    )
}

pub fn not_found() -> Html {
    page(
        "Not found",
        html! {
            h1 { "Not found" }
            p.empty { "That page or file doesn't exist. " a href="/" { "Back to the start." } }
        },
    )
}

/// One For you section: the files to show, best first.
pub struct ForYou<'a> {
    pub kind: Kind,
    pub files: &'a [FileEntry],
    /// Newest additions rather than recommendations (guests, and users
    /// with no likes, dislikes or log entries of this kind).
    pub newest: bool,
    /// Whether there are more than shown (the home sections link to their
    /// own page then).
    pub more: bool,
    /// `REC_DEBUG` reasons, for admins only.
    pub reasons: Option<&'a Reasons>,
    /// The viewer's watch history ([`Mark`]).
    pub history: &'a HashMap<MediaId, Watch>,
}

/// `/for-you/videos` or `/for-you/photos`.
pub fn for_you_href(kind: Kind) -> &'static str {
    match kind {
        Kind::Video => "/for-you/videos",
        Kind::Photo => "/for-you/photos",
    }
}

fn kind_heading(kind: Kind) -> &'static str {
    match kind {
        Kind::Video => "Videos",
        Kind::Photo => "Photos",
    }
}

/// A recommended file's card. With `reasons` (`REC_DEBUG`, admins only)
/// its sub-line also shows why it is there; a card with no reason is a
/// newest pick or a same-folder top-up.
fn rec_card(f: &FileEntry, reasons: Option<&Reasons>, history: &HashMap<MediaId, Watch>) -> Html {
    let origin = origin_name(&f.rel);
    let sub = html! {
        (origin)
        @if let Some(reasons) = reasons {
            div.rec-why {
                @match reasons.get(f.rel.as_str()) {
                    Some(why) => (why),
                    None => "not ranked",
                }
            }
        }
    };
    card_marked(
        &url("/view", &f.rel),
        Some(&f.rel),
        f.shape,
        f.display_name(),
        html! { (f.display_name()) },
        sub,
        Mark::of(f.kind, f.content, history),
    )
}

fn for_you_note(newest: bool) -> Html {
    html! {
        p.small-text {
            @if newest { "The newest additions. Like or log what you watch to get recommendations." }
            @else { "Picked for you from what you liked and logged." }
        }
    }
}

/// The home page: For you, a section of videos and one of photos.
/// `sections` holds only kinds with something to show; `open` is whether
/// the viewer may see any section of the library at all.
pub fn home(sections: &[ForYou<'_>], open: bool) -> Html {
    page(
        "For you",
        html! {
            h1 { "For you" }
            @if !open {
                p.empty { "Nothing here is open to you yet." }
            } @else if sections.is_empty() {
                p.empty { "There are no videos or photos yet." }
            }
            @for s in sections {
                @let id = format!("for-you-{}", <&str>::from(s.kind));
                section.for-you id=(id) {
                    h2 { (kind_heading(s.kind)) }
                    (for_you_note(s.newest))
                    div.grid {
                        @for f in s.files { (rec_card(f, s.reasons, s.history)) }
                    }
                    @if s.more {
                        nav.right-align {
                            a.button.border href=(for_you_href(s.kind)) {
                                span { "More " (kind_heading(s.kind).to_lowercase()) }
                                (beer::icon("arrow_forward"))
                            }
                        }
                    }
                }
            }
        },
    )
}

/// One kind's whole For you list, a page at a time.
pub struct ForYouPage<'a> {
    pub section: ForYou<'a>,
    /// The next page's `after` value, if there is one.
    pub next: Option<String>,
    /// The list was rebuilt since the page the viewer came from, so this
    /// starts over from the top.
    pub restarted: bool,
}

fn for_you_more(p: &ForYouPage<'_>) -> Html {
    html! {
        @if let Some(next) = &p.next {
            (controls::load_more(&format!("{}?after={next}", for_you_href(p.section.kind))))
        }
    }
}

/// The cards of one page and the link to the next; also the whole answer
/// to a `partial=1` request (static/scroll.js).
pub fn for_you_items(p: &ForYouPage<'_>) -> Html {
    html! {
        @for f in p.section.files { (rec_card(f, p.section.reasons, p.section.history)) }
        (for_you_more(p))
    }
}

/// The answer to a `partial=1` request whose list has been rebuilt: no
/// more cards (they would repeat or skip some), but a way to start over.
pub fn for_you_restart(kind: Kind) -> Html {
    html! {
        p.restart.s12 {
            "Your recommendations have been updated. "
            a.link href=(for_you_href(kind)) { "Start again from the top" }
            "."
        }
    }
}

pub fn for_you_page(p: &ForYouPage<'_>) -> Html {
    let heading = kind_heading(p.section.kind);
    page_with(
        &format!("For you: {heading}"),
        html! { script type="module" src=(assets::url("foryou.js")) {} },
        html! {
            nav.crumbs id="crumbs" {
                a href="/" { "For you" }
                span.sep { "/" }
                span.here { (heading) }
            }
            h1 { (heading) " for you" }
            (for_you_note(p.section.newest))
            @if p.restarted {
                p.small-text { "Your recommendations have been updated, so this list starts again from the top." }
            }
            @if p.section.files.is_empty() {
                p.empty { "Nothing to show yet." }
            }
            div.grid id="items" {
                @for f in p.section.files { (rec_card(f, p.section.reasons, p.section.history)) }
            }
            (for_you_more(p))
        },
    )
}

/// `tail` is the current item (a file); without it the last folder is current.
fn crumbs(rel: &str, tail: Option<&str>) -> Html {
    let parts: Vec<&str> = rel.split('/').collect();
    html! {
        nav.crumbs id="crumbs" {
            a href="/" { "Home" }
            @for (i, part) in parts.iter().enumerate() {
                span.sep { "/" }
                @let label = if i == 0 { section_label(part) } else { part };
                @if i + 1 == parts.len() && tail.is_none() {
                    span.here { (label) }
                } @else {
                    a href=(url("", &parts[..=i].join("/"))) { (label) }
                }
            }
            @if let Some(name) = tail {
                span.sep { "/" }
                span.here { (name) }
            }
        }
    }
}

fn card(
    href: &str,
    thumb_rel: Option<&str>,
    shape: Option<(u32, u32)>,
    title: &str,
    sub: &str,
    mark: Mark,
) -> Html {
    card_marked(
        href,
        thumb_rel,
        shape,
        title,
        html! { (title) },
        html! { (sub) },
        mark,
    )
}

/// What a card's picture is marked with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// Nothing: a photo or a folder.
    None,
    Video,
    /// A video the viewer started and hasn't finished: also a part-filled
    /// circle.
    Started,
    /// A video the viewer has watched to the end, even if they have started
    /// it again since: also a check mark.
    Watched,
}

impl Mark {
    /// The mark of the file with content ID `id`, for a viewer with this
    /// watch history.
    pub fn of(kind: Kind, id: Option<MediaId>, history: &HashMap<MediaId, Watch>) -> Mark {
        if kind == Kind::Photo {
            return Mark::None;
        }
        match id.and_then(|id| history.get(&id)) {
            Some(w) if w.watched => Mark::Watched,
            Some(_) => Mark::Started,
            None => Mark::Video,
        }
    }
}

/// A card whose title and sub-line are already rendered (search results
/// wrap matches in `<mark>`). `title_attr` is the plain-text tooltip.
///
/// The card convention (#87): a Beer `article` in a Beer `div.grid`, the
/// whole card one link, the 16:9 picture on top (the picture's own shape
/// in masonry, [`MASONRY`]), then a one-line title and a sub-line. Its Beer
/// grid spans, `s12 m4 l3`, give one column on phones, three on tablets and
/// four on laptops (two on phones and six on very wide screens in
/// `static/style.css`); outside a `.grid` they do nothing. `shape`, the
/// picture's width and height when known, goes in `data-shape`, which
/// `static/masonry.js` makes the picture's box before it loads.
pub fn card_marked(
    href: &str,
    thumb_rel: Option<&str>,
    shape: Option<(u32, u32)>,
    title_attr: &str,
    title: Html,
    sub: Html,
    mark: Mark,
) -> Html {
    let badges = html! {
        @if mark != Mark::None { span.kind-badge { "VIDEO" } }
        // static/preview.js adds the same elements to a page shown again
        // with Back.
        @match mark {
            Mark::Started => span.started-mark role="img" aria-label="In progress" title="In progress" { (beer::icon("clock_loader_40")) },
            Mark::Watched => span.watched-mark role="img" aria-label="Watched" title="Watched" { (beer::icon("check")) },
            Mark::None | Mark::Video => {}
        }
    };
    let shape = shape.map(|(w, h)| format!("{w} / {h}"));
    html! {
        article.card.no-padding.s12.m4.l3 {
            a href=(href) {
                @match thumb_rel {
                    // Video: static/preview.js shows the still at once and plays
                    // the animated preview over it on hover, once it is in.
                    Some(rel) if mark != Mark::None => div.thumb data-shape=[&shape] data-preview=(url("/preview", rel)) data-thumb=(url("/thumb", rel)) {
                        noscript { img src=(url("/thumb", rel)) loading="lazy" alt=""; }
                        (badges)
                    },
                    // A failed thumbnail just leaves the striped placeholder showing.
                    Some(rel) => div.thumb data-shape=[&shape] { img src=(url("/thumb", rel)) loading="lazy" alt=""; },
                    None => div.thumb { (badges) },
                }
                div.meta {
                    div.title.truncate title=(title_attr) { (title) }
                    div.sub { (sub) }
                }
            }
        }
    }
}

/// A card for something that can't be opened (a file that is gone or
/// hidden): no link, an empty picture, dimmed.
pub fn card_placeholder(title: &str, sub: Html) -> Html {
    html! {
        article.card.gone.no-padding.s12.m4.l3 {
            div.thumb {}
            div.meta {
                div.title.truncate title=(title) { (title) }
                div.sub { (sub) }
            }
        }
    }
}

/// Cards per page (and per infinite-scroll batch).
pub const PAGE_SIZE: usize = 60;

/// The listing settings a browse URL carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BrowseQuery {
    pub order: Order,
    pub kind: Option<Kind>,
}

impl BrowseQuery {
    /// Query string for these settings with `kind` replaced, optionally
    /// resuming after a cursor.
    pub fn href(&self, kind: Option<Kind>, after: Option<&str>) -> String {
        let mut q = form_urlencoded::Serializer::for_suffix(String::from("?"), 1);
        if let Some(kind) = kind {
            q.append_pair("kind", kind.into());
        }
        q.append_pair("sort", self.order.sort.into());
        q.append_pair("dir", self.order.dir.into());
        q.append_pair("folders", self.order.folders.into());
        if let Some(after) = after {
            q.append_pair("after", after);
        }
        q.finish()
    }
}

pub struct Browse<'a> {
    /// Folder being shown, relative to the media root (e.g. `pro/Studio/Sub`).
    pub rel: &'a str,
    pub page: &'a Page,
    pub query: BrowseQuery,
    /// The viewer's watch history ([`Mark`]).
    pub history: &'a HashMap<MediaId, Watch>,
}

fn item_card(item: &index::Item, history: &HashMap<MediaId, Watch>) -> Html {
    match item {
        index::Item::Dir(d) => card(
            &url("", &d.rel),
            d.cover.as_ref().map(CardThumb::rel),
            d.shape,
            &d.name,
            &format!("{} items · {}", d.count, fmt::bytes(d.total)),
            Mark::None,
        ),
        index::Item::File(f) => card(
            &url("/view", &f.rel),
            Some(&f.rel),
            f.shape,
            f.display_name(),
            &format!("{} · {}", f.kind.label(), fmt::bytes(f.size)),
            Mark::of(f.kind, f.content, history),
        ),
    }
}

/// The cards of a page followed by the link to the next one, if any. Also
/// the whole response to a `partial=1` request (static/scroll.js).
pub fn browse_items(b: &Browse<'_>) -> Html {
    html! {
        @for item in &b.page.items { (item_card(item, b.history)) }
        (more_link(b))
    }
}

fn more_link(b: &Browse<'_>) -> Html {
    html! {
        @if let Some(next) = &b.page.next {
            (controls::load_more(&b.query.href(b.query.kind, Some(&next.encode()))))
        }
    }
}

pub fn browse(b: &Browse<'_>) -> Html {
    let depth = b.rel.split('/').count();
    let section = b.rel.split('/').next().unwrap_or_default();
    let title = if depth == 1 {
        section_label(b.rel)
    } else {
        b.rel.rsplit('/').next().unwrap_or(b.rel)
    };
    let dirs_heading = match (defs::defs().get(section).map(|s| s.kind), depth == 1) {
        (Some(Type::Pro), true) => "Studios",
        (Some(Type::Pro), false) => "Sub-studios",
        (Some(Type::Amateur), true) => "People",
        (Some(Type::Amateur), false) => "Collections",
        (None, _) => "Folders",
    };
    let p = b.page;
    let q = b.query;
    let n_files = p.videos + p.photos;
    let order = q.order;

    page_with(
        title,
        html! { script type="module" src=(assets::url("browse.js")) {} },
        html! {
            (crumbs(b.rel, None))
            h1 { (title) }

            @if p.dirs + n_files == 0 {
                p.empty { "Nothing here yet — add files to this folder on disk." }
            } @else {
                div.row.groupbar {
                    form.row.browsebar method="get" data-browse {
                        @if let Some(kind) = q.kind {
                            input type="hidden" name="kind" value=(<&str>::from(kind));
                        }
                        (controls::sort_select("browse-sort", &SortBy::BROWSE, order.sort))
                        (controls::direction_select("browse-dir", order.dir))
                        @if p.dirs > 0 && n_files > 0 {
                            (controls::select("browse-folders", "folders", dirs_heading,
                                FolderPlacement::ALL.map(|f| {
                                    let label = match f {
                                        FolderPlacement::First => "First",
                                        FolderPlacement::Last => "Last",
                                        FolderPlacement::Mixed => "Mixed with files",
                                    };
                                    (<&str>::from(f), label, order.folders == f)
                                })))
                        } @else {
                            input type="hidden" name="folders" value=(<&str>::from(order.folders));
                        }
                        noscript { button.border type="submit" { "Apply" } }
                    }
                    @if n_files > 0 {
                        div.row.tiny-space.chips {
                            (kind_chip(q, None, "All", n_files))
                            (kind_chip(q, Some(Kind::Video), "Videos", p.videos))
                            (kind_chip(q, Some(Kind::Photo), "Photos", p.photos))
                        }
                    }
                    (layout_toggle(&(url("", b.rel) + &q.href(q.kind, None))))
                }
                div.grid id="items" {
                    @for item in &p.items { (item_card(item, b.history)) }
                }
                (more_link(b))
            }
        },
    )
}

/// A Beer filter chip for one kind of file; the current one is filled and
/// ticked. static/browse.js finds them by `data-kind`.
fn kind_chip(q: BrowseQuery, kind: Option<Kind>, label: &str, n: usize) -> Html {
    let on = q.kind == kind;
    html! {
        a.chip.secondary-container[on] data-kind=(kind.map_or("", <&str>::from)) href=(q.href(kind, None))
            aria-current=[on.then_some("true")] {
            @if on { (beer::icon("check")) }
            (label) " (" (n) ")"
        }
    }
}

// ---------------------------------------------------------------- item page

pub struct Item<'a> {
    pub rel: &'a str,
    pub name: &'a str,
    pub kind: Kind,
    pub size: u64,
    /// "More like this": recommendations, then files from the same folder.
    pub related: &'a [FileEntry],
    /// `REC_DEBUG` reasons for `related`, for admins only.
    pub reasons: Option<&'a Reasons>,
    /// The viewer's watch history, for the marks in `related`.
    pub history: &'a HashMap<MediaId, Watch>,
    pub meta: ItemMeta<'a>,
    /// Whether the editor controls are rendered (otherwise a read-only
    /// summary). Only honoured when the metadata is ready.
    pub editable: bool,
    /// Whether the delete button is rendered (admins, while there is a
    /// trash).
    pub deletable: bool,
    /// Whether the video has a sidecar still the editor can offer as its cover.
    pub sidecar: bool,
    /// Ratings and the orgasm log button (empty for photos).
    pub user_bar: Html,
}

/// What the metadata pass knows about the file.
#[derive(Clone, Copy, Debug)]
pub enum ItemMeta<'a> {
    /// No metadata support for this file type: the page is the plain viewer.
    Unsupported,
    /// The background pass hasn't read this file (or this version) yet.
    Pending,
    /// The pass couldn't read it; the message says why.
    Unreadable(&'a str),
    Ready {
        snapshot: &'a Snapshot,
        /// Opaque version token of `snapshot`; echoed back by the editor as `expected_etag`.
        etag: &'a str,
    },
}

impl<'a> Item<'a> {
    fn snapshot(&self) -> Option<&'a Snapshot> {
        match self.meta {
            ItemMeta::Ready { snapshot, .. } => Some(snapshot),
            _ => None,
        }
    }

    fn etag(&self) -> Option<&'a str> {
        match self.meta {
            ItemMeta::Ready { etag, .. } => Some(etag),
            _ => None,
        }
    }
}

pub fn item(i: &Item<'_>) -> Html {
    let parent = i.rel.rsplit_once('/').map_or("", |(p, _)| p);
    let file_url = url("/file", i.rel);
    let user = viewer().identity().is_user();
    let shown = i
        .snapshot()
        .and_then(|s| s.metadata.display_title())
        .unwrap_or(i.name);
    page(
        shown,
        html! {
            (crumbs(parent, Some(shown)))
            div.watch {
                div.watch-main {
                    div.viewer {
                        @match i.kind {
                            Kind::Video => {
                                video controls preload="metadata" poster=(url("/thumb", i.rel)) src=(file_url) {
                                    "This browser can't play this format."
                                    @if user { " Use the download button instead." }
                                }
                            }
                            Kind::Photo => {
                                a href=(file_url) { img src=(file_url) alt=(i.name); }
                            }
                        }
                    }
                    (item_head(i.snapshot(), i.name))
                    div.watch-bar {
                        (origin(i.rel))
                        div.watch-actions {
                            (i.user_bar)
                            @if user {
                                a.button.circle.fill href=(url("/download", i.rel)) title="Download" aria-label="Download" {
                                    (beer::icon("download"))
                                }
                                a.button.circle.fill href=(url("/share", i.rel)) rel="nofollow" title="Share link" aria-label="Share link" {
                                    (beer::icon("share"))
                                }
                            }
                            @if i.deletable { (delete_button(i.rel, i.name)) }
                        }
                    }
                    @if !matches!(i.meta, ItemMeta::Unsupported) { (details_panel(i)) }
                }
                @if !i.related.is_empty() {
                    aside.watch-side aria-labelledby="related-h" {
                        h2 #related-h { "More like this" }
                        div.related {
                            @for f in i.related { (rec_card(f, i.reasons, i.history)) }
                        }
                    }
                }
            }
        },
    )
}

/// Moves the file to the trash (#214), after asking in a dialog.
fn delete_button(rel: &str, name: &str) -> Html {
    html! {
        button.circle.fill type="button" popovertarget="delete-dialog" title="Delete" aria-label="Delete" {
            (beer::icon("delete"))
        }
        dialog #delete-dialog popover {
            h2.auth-dialog-title { "Move to the trash?" }
            p { (name) " goes to the trash, where an admin can restore it or delete it for good." }
            div.row.right-align {
                button.transparent type="button" popovertarget="delete-dialog" popovertargetaction="hide" { "Cancel" }
                form method="post" action="/admin/delete" {
                    input type="hidden" name="path" value=(rel);
                    button.error type="submit" { (beer::icon("delete")) span { "Move to the trash" } }
                }
            }
        }
    }
}

fn size_or(snap_size: u64, fallback: u64) -> u64 {
    if snap_size == 0 { fallback } else { snap_size }
}

/// The title under the player. `static/editor.js` swaps it for the
/// server's fresh copy after a save.
fn item_head(s: Option<&Snapshot>, name: &str) -> Html {
    let title = s.and_then(|s| s.metadata.display_title()).unwrap_or(name);
    html! {
        div.itemhead id="item-head" data-fallback-title=(name) {
            h1.itemtitle { (title) }
        }
    }
}

/// A card's sub-line: where the file comes from, like a channel name. The
/// innermost studio or collection, else the folder performer, else the
/// folder.
fn origin_name(rel: &str) -> &str {
    let attrs = PathAttrs::of(rel);
    attrs
        .studios
        .last()
        .or_else(|| attrs.collections.last())
        .copied()
        .or(attrs.performer)
        .unwrap_or_else(|| {
            let parent = rel.rsplit_once('/').map_or("", |(p, _)| p);
            parent.rsplit('/').next().unwrap_or(parent)
        })
}

/// Where the file sits, like a channel name: its studios (pro sections) or
/// collections (amateur sections), each linked to its folder.
fn origin(rel: &str) -> Html {
    let attrs = PathAttrs::of(rel);
    let (label, chain): (&str, Vec<(&str, String)>) = if attrs.studios.is_empty() {
        let chain = attrs
            .collections
            .iter()
            .enumerate()
            .filter_map(|(i, c)| Some((*c, attrs.collection_rel(i)?)))
            .collect();
        ("Collection", chain)
    } else {
        let chain = attrs
            .studios
            .iter()
            .enumerate()
            .filter_map(|(i, c)| Some((*c, attrs.studio_rel(i)?)))
            .collect();
        ("Studio", chain)
    };
    html! {
        div.origin {
            @if !chain.is_empty() {
                span.sr-only { (label) ": " }
                @for (n, (name, folder)) in chain.iter().enumerate() {
                    @if n > 0 { span.chainsep aria-hidden="true" { "›" } }
                    a href=(url("", folder)) title=(label) { (name) }
                }
            }
        }
    }
}

/// `/search` with only one filter set: every file with that performer or tag.
fn filter_href(facet: &str, value: &str) -> String {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair(facet, value)
        .finish();
    format!("/search?{query}")
}

/// One panel for everything about the file: what can be edited on top,
/// then a separator and what the file itself says (format, streams). The
/// pencil swaps the top part for the editor.
fn details_panel(i: &Item<'_>) -> Html {
    let snap = i.snapshot();
    let editable = i.editable && snap.is_some();
    html! {
        article.border.details id="details" aria-labelledby="details-h" {
            div.details-head {
                h2 id="details-h" { "Details" }
                @if editable {
                    button.circle.transparent #edit-toggle type="button" title="Edit metadata" aria-label="Edit metadata"
                        aria-expanded="false" aria-controls="editor" {
                        (beer::icon("edit"))
                    }
                }
            }
            @if let (true, Some(s)) = (editable, snap) { (editor_panel(i, s)) }
            (meta_view(i))
            @if let Some(s) = snap {
                hr.medium;
                (info_panel(&s.info, i.size, i.name))
            }
        }
    }
}

// ---- info panel

fn stream_kind_label(k: Option<StreamKind>) -> &'static str {
    match k {
        Some(StreamKind::Video) => "Video",
        Some(StreamKind::Audio) => "Audio",
        Some(StreamKind::Subtitle) => "Subtitle",
        Some(StreamKind::Other) | None => "Stream",
    }
}

fn stream_desc(s: &StreamInfo) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !s.codec.is_empty() {
        parts.push(match s.profile.as_deref().filter(|p| !p.is_empty()) {
            Some(p) => format!("{} ({p})", s.codec),
            None => s.codec.clone(),
        });
    }
    if let (Some(w), Some(h)) = (s.width, s.height) {
        parts.push(format!("{w}×{h}"));
    }
    if let Some(f) = s.fps.filter(|f| f.is_finite() && *f > 0.0) {
        parts.push(format!("{} fps", trim_num(f, 3)));
    }
    if let Some(c) = s.channels.filter(|c| *c > 0) {
        parts.push(channels(c));
    }
    if let Some(r) = s.sample_rate.filter(|r| *r > 0) {
        parts.push(format!("{} kHz", trim_num(f64::from(r) / 1000.0, 1)));
    }
    if let Some(l) = s
        .language
        .as_deref()
        .filter(|l| !l.is_empty() && *l != "und")
    {
        parts.push(l.to_owned());
    }
    if let Some(b) = s.bit_rate.filter(|b| *b > 0) {
        parts.push(bit_rate(b));
    }
    if parts.is_empty() {
        "unknown".into()
    } else {
        parts.join(" · ")
    }
}

/// The one-line summary of what the file is, shown while the full list
/// is folded away.
fn tech_line(info: &FileInfo, size: u64) -> String {
    let mut parts = Vec::new();
    if let (Some(w), Some(h)) = (info.width, info.height) {
        parts.push(format!("{w}×{h}"));
    }
    if let Some(v) = info
        .streams
        .iter()
        .find(|s| s.kind == Some(StreamKind::Video) && !s.codec.is_empty())
    {
        parts.push(v.codec.clone());
    }
    if let Some(d) = info.duration_secs {
        parts.push(duration_hms(d));
    }
    parts.push(fmt::bytes(size));
    if !info.container.is_empty() {
        parts.push(info.container.clone());
    }
    parts.join(" · ")
}

fn info_panel(info: &FileInfo, fallback_size: u64, name: &str) -> Html {
    let size = size_or(info.size, fallback_size);
    html! {
        details.fileinfo id="info-panel" {
            summary {
                span.subhead { "File" }
                span.techline { (tech_line(info, size)) }
            }
            dl.kv {
                dt { "Name" } dd { (name) }
                @if !info.container.is_empty() {
                    dt { "Container" } dd { (info.container) }
                }
                dt { "Size" } dd { (fmt::bytes(size)) }
                @if let Some(d) = info.duration_secs {
                    dt { "Duration" } dd { (duration_hms(d)) }
                }
                @if let Some(b) = info.bit_rate.filter(|b| *b > 0) {
                    dt { "Bit rate" } dd { (bit_rate(b)) }
                }
                @if let (Some(w), Some(h)) = (info.width, info.height) {
                    dt { "Resolution" } dd { (w) "×" (h) }
                }
                @for (k, v) in &info.extra {
                    dt { (k) } dd { (v) }
                }
            }
            @if !info.streams.is_empty() {
                h3.subhead { "Streams" }
                ol.streams {
                    @for s in &info.streams {
                        li {
                            span.skind { (stream_kind_label(s.kind)) }
                            span.sdesc { (stream_desc(s)) }
                        }
                    }
                }
            }
        }
    }
}

// ---- shared metadata bits

fn field_label(f: Field) -> &'static str {
    strum::EnumMessage::get_message(&f).unwrap_or_default()
}

/// The raw key a value was read from, when that is not where a save would put it.
fn fallback_key(s: &Snapshot, f: Field) -> Option<&str> {
    match (s.provenance.get(&f), s.write_targets.get(&f)) {
        (Some(p), Some(t)) if p != t => Some(p.as_str()),
        _ => None,
    }
}

fn prov_hint(s: &Snapshot, f: Field) -> Html {
    let key = fallback_key(s, f);
    html! {
        span.prov data-prov-for=(<&str>::from(f)) hidden[key.is_none()] {
            @if let Some(k) = key { "from " code { (k) } " (fallback)" }
        }
    }
}

fn cover_info_line(c: &CoverInfo) -> String {
    let mut parts = vec![
        c.mime.clone(),
        format!("animated: {}", if c.animated { "yes" } else { "no" }),
    ];
    if let (Some(w), Some(h)) = (c.width, c.height) {
        parts.push(format!("{w}×{h}"));
    }
    parts.push(fmt::bytes(c.bytes));
    parts.join(" · ")
}

/// `/cover` (the still) or `/cover-preview` (the animated preview) of `rel`.
fn cover_url(route: &str, rel: &str, etag: Option<&str>) -> String {
    let base = url(route, rel);
    match etag {
        Some(e) => format!("{base}?v={}", utf8_percent_encode(e, SEGMENT)),
        None => base,
    }
}

/// Only http(s) values become links; anything else is shown as plain text.
fn linkable(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

// ---- read-only view

/// The metadata for casual viewing: only what is set, performers and tags
/// linked to every other file that has them. The folder's person counts
/// as a performer even before the metadata pass has read the file.
fn meta_view(i: &Item<'_>) -> Html {
    let attrs = PathAttrs::of(i.rel);
    let empty = Metadata::default();
    let m = i.snapshot().map_or(&empty, |s| &s.metadata);
    let performers = attrs.performers(m);
    let date = m.date.as_deref().filter(|d| !d.is_empty());
    let description = m.description.as_deref().filter(|d| !d.trim().is_empty());
    let source = m.source.as_deref().filter(|d| !d.is_empty());
    let nothing = performers.is_empty()
        && date.is_none()
        && m.tags.is_empty()
        && description.is_none()
        && source.is_none();
    html! {
        div.metaview id="meta-view" {
            @if !performers.is_empty() || date.is_some() || !m.tags.is_empty() || source.is_some() {
                dl.facts {
                    @if !performers.is_empty() {
                        dt { "Performers" }
                        dd {
                            ul.chipset role="list" {
                                @for p in &performers {
                                    li { a.chip href=(filter_href("performer", p)) title=(format!("Everything with {p}")) { (p) } }
                                }
                            }
                        }
                    }
                    @if let Some(d) = date {
                        dt { "Released" } dd { (d) }
                    }
                    @if !m.tags.is_empty() {
                        dt { "Tags" }
                        dd {
                            ul.chipset role="list" {
                                @for t in &m.tags {
                                    li { a.chip href=(filter_href("tag", t)) { (t) } }
                                }
                            }
                        }
                    }
                    @if let Some(u) = source {
                        dt { "Source" }
                        dd.wrapany {
                            @if linkable(u) {
                                a.link href=(u) rel="noopener noreferrer nofollow external" { (u) }
                            } @else { (u) }
                        }
                    }
                }
            }
            @if let Some(d) = description { p.description.prewrap { (d) } }
            @match i.meta {
                ItemMeta::Pending => {
                    p.meta-empty data-meta="pending" { "Metadata pending. It's read in the background; reload in a moment." }
                }
                ItemMeta::Unreadable(why) => {
                    p.meta-empty data-meta="unreadable" { "This file's metadata couldn't be read: " (why) }
                }
                _ if nothing => {
                    p.meta-empty { "No details yet." @if i.editable { " Use the pencil to add some." } }
                }
                _ => {}
            }
        }
    }
}

// ---- editor

/// What the server knows about where a field's value lives: the raw key
/// it was read from (when that's a fallback) and the key a save writes.
fn field_meta(s: &Snapshot, f: Field) -> Html {
    html! {
        div.fieldmeta {
            (prov_hint(s, f))
            @if let Some(t) = s.write_targets.get(&f) {
                span.writes { "writes to " code { (t) } }
            }
        }
    }
}

/// The supporting text under a Beer field: the hint, and the error that
/// `static/editor.js` fills in (it marks the `.field` `invalid`, which
/// swaps the hint for the error).
fn field_foot(f: Field, hint: &str) -> Html {
    let k = <&str>::from(f);
    html! {
        output id=(format!("h-{k}")) { (hint) }
        output.invalid id=(format!("e-{k}")) data-error-for=(k) role="alert" hidden {}
    }
}

fn described(f: Field) -> String {
    let k = <&str>::from(f);
    format!("h-{k} e-{k}")
}

/// A list field edited as chips. With `suggest` (a JSON URL listing known
/// values, like `/api/performers`) the input becomes a combobox and
/// `editor.js` offers completions from that list. Drawn as a Beer outlined
/// field, the chips and the input inside the outline.
fn chip_field(
    s: &Snapshot,
    f: Field,
    values: &[String],
    placeholder: &str,
    hint: &str,
    suggest: Option<&str>,
) -> Html {
    let k = <&str>::from(f);
    let input_id = format!("f-{k}");
    let list_id = format!("{input_id}-suggestions");
    html! {
        div.editfield data-field=(k) {
            div.field.label.border.chip-input {
                div.chipfield data-chipfield=(k) data-suggest=[suggest] {
                    ul.chiplist role="list" aria-label=(field_label(f)) {
                        @for v in values {
                            li.chip data-value=(v) {
                                span.chiptext { (v) }
                                button.transparent.circle.chip-x type="button" aria-label=(format!("Remove {v}")) { (beer::icon("close")) }
                            }
                        }
                    }
                    @if suggest.is_some() {
                        input id=(input_id) type="text" autocomplete="off" autocapitalize="off" spellcheck="false"
                            placeholder=(placeholder) aria-describedby=(described(f))
                            role="combobox" aria-autocomplete="list" aria-expanded="false" aria-controls=(list_id);
                        ul.suggestions id=(list_id) role="listbox" aria-label=(format!("Suggested {}", field_label(f).to_lowercase())) hidden {}
                    } @else {
                        input id=(input_id) type="text" autocomplete="off" autocapitalize="off" spellcheck="false"
                            placeholder=(placeholder) aria-describedby=(described(f));
                    }
                }
                label.active for=(input_id) { (field_label(f)) }
                (field_foot(f, hint))
            }
            (field_meta(s, f))
        }
    }
}

fn text_field(
    s: &Snapshot,
    f: Field,
    value: Option<&str>,
    kind: &str,
    placeholder: &str,
    hint: &str,
) -> Html {
    let k = <&str>::from(f);
    let id = format!("f-{k}");
    html! {
        div.editfield data-field=(k) {
            div.field.label.border {
                // `.active` keeps Beer's outline open around the raised label
                // even while the placeholder shows.
                input.active id=(id) name=(k) type=(kind) value=(value.unwrap_or(""))
                    placeholder=(placeholder) autocomplete="off" aria-describedby=(described(f));
                label.active for=(id) { (field_label(f)) }
                (field_foot(f, hint))
            }
            (field_meta(s, f))
        }
    }
}

fn editor_panel(i: &Item<'_>, s: &Snapshot) -> Html {
    let m = &s.metadata;
    let supports_cover = i.kind == Kind::Video;
    html! {
        div.editor id="editor" {
            div.banner.error-container id="conflict-banner" role="alert" hidden {
                span { "This file changed on disk. Your edits were not saved; reload to see the current version." }
                button.small type="button" id="conflict-reload" { "Reload" }
            }
            form id="meta-form" novalidate autocomplete="off"
                data-api=(url("/api/meta", i.rel))
                data-etag=[i.etag()]
                data-cover-base=(url("/cover", i.rel))
                data-preview-base=(url("/cover-preview", i.rel))
            {
                fieldset.plain id="meta-fields" {
                    legend.sr-only { "Metadata fields" }
                    (text_field(s, Field::Title, m.title.as_deref(), "text", "Untitled", ""))
                    (chip_field(s, Field::Performers, &m.performers, "Add a performer", "Press Enter or comma to add. Pasting a list adds each entry.", Some("/api/performers")))
                    (text_field(s, Field::Date, m.date.as_deref(), "text", "YYYY-MM-DD", "YYYY, YYYY-MM, YYYY-MM-DD or an RFC 3339 date-time."))
                    (chip_field(s, Field::Tags, &m.tags, "Add a tag", "Lower-case, no commas. Press Enter or comma to add.", None))
                    div.editfield data-field="description" {
                        div.field.label.border.textarea {
                            textarea.active id="f-description" name="description" aria-describedby=(described(Field::Description)) {
                                (m.description.as_deref().unwrap_or(""))
                            }
                            label.active for="f-description" { (field_label(Field::Description)) }
                            (field_foot(Field::Description, ""))
                        }
                        (field_meta(s, Field::Description))
                    }
                    (text_field(s, Field::Source, m.source.as_deref(), "url", "https://", "An http:// or https:// URL."))
                    @if supports_cover { (cover_editor(i, s)) }
                }
                div.editor-actions {
                    button type="submit" id="save-btn" disabled { "Save" }
                    button.border type="button" id="revert-btn" disabled { "Revert" }
                    span.hint id="save-status" { "No changes" }
                }
            }
            div.toasts id="toasts" role="status" aria-live="polite" aria-atomic="false" {}
            script type="module" src=(assets::url("editor.js")) defer {}
        }
    }
}

/// The two pictures of a video: the still and the animated preview, each
/// with its own controls (`static/editor.js` drives them). Uploads go to the
/// slot that fits them, whichever section they were dropped on.
fn cover_editor(i: &Item<'_>, s: &Snapshot) -> Html {
    html! {
        div.covers {
            (cover_slot(i, Picture::Still, s.cover.as_ref()))
            (cover_slot(i, Picture::Animated, s.preview.as_ref()))
        }
        p.hint {
            "Drop an image onto either section or paste one from the clipboard: a still image becomes the cover (PNG and JPEG are converted to WebP), an animated WebP the preview, kept as it is. The generated ones are made from the video itself."
        }
    }
}

fn cover_slot(i: &Item<'_>, slot: Picture, info: Option<&CoverInfo>) -> Html {
    // The still keeps the `cover` names it always had.
    let (p, title, route, choose, none) = match slot {
        Picture::Still => ("cover", "Cover", "/cover", "Choose image…", "No cover"),
        Picture::Animated => (
            "preview",
            "Animated preview",
            "/cover-preview",
            "Choose animated WebP…",
            "No animated preview",
        ),
    };
    let (generate, generate_label) = match slot {
        Picture::Still => ("still", "Use generated still"),
        Picture::Animated => ("animated", "Use generated preview"),
    };
    let has = info.is_some();
    let id = |part: &str| format!("{p}-{part}");
    html! {
        section.cover id=(id("section")) data-cover-slot=(p) data-has-cover=(has) aria-labelledby=(id("h")) {
            h3.subhead id=(id("h")) { (title) }
            div.cover-frame {
                img id=(id("img")) alt=(format!("Current {}", title.to_lowercase())) hidden[!has] src=[has.then(|| cover_url(route, i.rel, i.etag()))];
                div.cover-empty id=(id("empty")) hidden[has] { (none) }
                span.cover-badge id=(id("badge")) hidden { "Not saved yet" }
            }
            p.cover-info id=(id("info")) {
                @if let Some(c) = info { (cover_info_line(c)) } @else { (none) }
            }
            div.progress id=(id("progress")) hidden {
                progress max="100" aria-label="Upload progress" {}
                span.hint id=(id("progress-text")) {}
            }
            div.cover-actions {
                button.border.small type="button" id=(id("choose")) { (choose) }
                button.border.small type="button" id=(id("gen")) data-generate=(generate) { (generate_label) }
                @if slot == Picture::Still && i.sidecar {
                    button.border.small type="button" id=(id("sidecar")) data-generate="sidecar" { "Use sidecar image" }
                }
                button.border.small type="button" id=(id("remove")) disabled[!has] { "Remove" }
                button.border.small type="button" id=(id("undo")) hidden { "Undo" }
                input type="file" id=(id("file")) accept=(if slot == Picture::Animated { "image/webp" } else { "image/*" }) hidden aria-label=(format!("{title} file"));
            }
            p.field-error.error-text id=(format!("e-{p}")) data-error-for=(p) role="alert" hidden {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::model::{CoverInfo, Field, Metadata, Snapshot, StreamInfo, StreamKind};

    const HOSTILE: &str = "<script>alert(1)</script> \"q\" & 'a'";

    fn hostile_snapshot(video: bool) -> Snapshot {
        let mut s = Snapshot {
            metadata: Metadata {
                title: Some(format!("T {HOSTILE}")),
                performers: vec![format!("P {HOSTILE}"), "Second".into()],
                date: Some(format!("D {HOSTILE}")),
                tags: vec![format!("tag {HOSTILE}"), "plain".into()],
                description: Some(format!("Desc {HOSTILE}")),
                source: Some(format!("javascript:{HOSTILE}")),
            },
            ..Snapshot::default()
        };
        s.info.container = format!("C {HOSTILE}");
        s.info.size = 123_456_789;
        s.info.duration_secs = Some(3725.4);
        s.info.bit_rate = Some(4_200_000);
        s.info.width = Some(1920);
        s.info.height = Some(1080);
        s.info
            .extra
            .insert(format!("K {HOSTILE}"), format!("V {HOSTILE}"));
        s.info.streams = vec![
            StreamInfo {
                kind: Some(StreamKind::Video),
                codec: format!("h264 {HOSTILE}"),
                profile: Some("High".into()),
                width: Some(1920),
                height: Some(1080),
                fps: Some(29.97),
                bit_rate: Some(4_000_000),
                ..StreamInfo::default()
            },
            StreamInfo {
                kind: Some(StreamKind::Audio),
                codec: "aac".into(),
                channels: Some(2),
                sample_rate: Some(48_000),
                bit_rate: Some(128_000),
                language: Some(format!("l {HOSTILE}")),
                ..StreamInfo::default()
            },
        ];
        for f in Field::ALL {
            s.write_targets.insert(f, format!("W {HOSTILE}"));
            s.provenance.insert(f, format!("R {HOSTILE}"));
        }
        if video {
            s.cover = Some(CoverInfo {
                mime: format!("image/webp {HOSTILE}"),
                animated: true,
                bytes: 2048,
                width: Some(640),
                height: Some(360),
            });
        }
        s
    }

    fn render(kind: Kind, snap: Option<&Snapshot>, editable: bool) -> String {
        let name = format!("n {HOSTILE}.mp4");
        let rel = format!("pro/S/{name}");
        let related = [FileEntry {
            name: format!("prev {HOSTILE}"),
            title: None,
            rel: format!("pro/{HOSTILE}/p"),
            kind,
            size: 1,
            stamp: None,
            shape: None,
            content: None,
        }];
        item(&Item {
            rel: &rel,
            name: &name,
            kind,
            size: 10,
            related: &related,
            reasons: None,
            history: &HashMap::new(),
            sidecar: false,
            meta: snap.map_or(ItemMeta::Unsupported, |snapshot| ItemMeta::Ready {
                snapshot,
                etag: "1\"2<x>-3",
            }),
            editable,
            deletable: false,
            user_bar: html! {},
        })
        .into_string()
    }

    fn assert_safe(out: &str) {
        assert!(!out.contains("<script>alert"), "raw script tag in output");
        assert!(
            !out.contains("alert(1)</script>"),
            "raw closing script in output"
        );
        // The hostile value has ` "q" &`; the header's `name="q"` is ours.
        assert!(!out.contains(" \"q\" &"), "unescaped quote in output");
    }

    #[test]
    fn status_panel_is_off_unless_enabled() {
        // Outside the guard, pages are rendered for a stranger.
        let html = page("t", html! {}).into_string();
        assert!(!html.contains("status-button"));
        assert!(!html.contains("status.js"));
    }

    #[test]
    fn the_search_page_query_lives_in_the_header() {
        let user = Principal::bare(vaultauth::fixtures::user(1));
        let out = VIEWER.sync_scope(user.clone(), || {
            search_page("t", html! {}, html! {}, "a \"b\"").into_string()
        });
        assert!(
            out.contains(r#"<header class="fixed surface-container searching" id="top">"#),
            "{out}"
        );
        assert!(out.contains(r#"value="a &quot;b&quot;""#), "{out}");
        assert!(!out.contains("autofocus"));
        let empty = VIEWER.sync_scope(user.clone(), || {
            search_page("t", html! {}, html! {}, "").into_string()
        });
        assert!(empty.contains("autofocus"), "{empty}");
        // Elsewhere the box starts empty and folded on phones.
        let other = VIEWER.sync_scope(user, || page("t", html! {}).into_string());
        assert!(
            other.contains(r#"<header class="fixed surface-container" id="top">"#),
            "{other}"
        );
        assert!(!other.contains("autofocus"));
    }

    /// #74: between the phone breakpoint and full desktop width the search
    /// box covered the menu bar icons, because the side tracks of `.top`
    /// could shrink to nothing while the box kept its 40rem. (Since #85 the
    /// grid is on `.topbar`, the `nav` inside the Beer `header`.) The sides must
    /// keep a `max-content` minimum so only the box gives way. (Checked in
    /// Chromium at every width from 721 to 1400 px when this was fixed; CI
    /// has no browser, so this pins the rule itself.)
    #[test]
    fn menu_bar_sides_never_shrink_under_the_search_box() {
        let css = include_str!("../static/style.css");
        let block = css
            .split("\n.topbar {")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .expect("a .topbar rule");
        let value = block
            .split("grid-template-columns:")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .expect(".topbar sets grid-template-columns")
            .trim();
        // Split into tracks on spaces outside parentheses.
        let (mut tracks, mut depth, mut cur) = (Vec::new(), 0, String::new());
        for c in value.chars() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                ' ' if depth == 0 => {
                    tracks.push(std::mem::take(&mut cur));
                    continue;
                }
                _ => {}
            }
            cur.push(c);
        }
        tracks.push(cur);
        assert_eq!(tracks.len(), 3, "{value}");
        for side in [&tracks[0], &tracks[2]] {
            assert!(side.starts_with("minmax(max-content,"), "{value}");
        }
        assert!(tracks[1].starts_with("minmax(0,"), "{value}");
    }

    #[test]
    fn status_panel_renders_an_icon_with_a_popover() {
        let html = status_panel().into_string();
        assert!(html.contains(r#"popovertarget="status-panel""#));
        assert!(html.contains(r#"id="status-panel""#));
        assert!(html.contains(&format!(r#"src="{}""#, assets::url("status.js"))));
        // Beer conventions (#91): an icon button and a popover dialog.
        assert!(
            html.contains(r#"class="circle transparent status-button""#),
            "{html}"
        );
        assert!(
            html.contains(r#"<dialog class="status-panel" id="status-panel" popover"#),
            "{html}"
        );
        assert!(!html.contains("<svg"), "{html}");
    }

    #[test]
    fn editor_escapes_everything() {
        for kind in [Kind::Video, Kind::Photo] {
            let snap = hostile_snapshot(kind == Kind::Video);
            let out = render(kind, Some(&snap), true);
            assert_safe(&out);
            let esc = "&lt;script&gt;alert(1)&lt;/script&gt; &quot;q&quot; &amp; 'a'";
            for prefix in [
                "T ",
                "P ",
                "D ",
                "tag ",
                "Desc ",
                "javascript:",
                "C ",
                "K ",
                "V ",
                "W ",
                "R ",
            ] {
                assert!(
                    out.contains(&format!("{prefix}{esc}")),
                    "missing escaped {prefix:?}"
                );
            }
            assert!(out.contains("id=\"meta-form\""));
            assert!(out.contains(&format!(r#"src="{}""#, assets::url("editor.js"))));
            assert!(out.contains("data-etag="));
            assert!(out.contains("Remove P "));
            // Performers complete from the server's list; tags don't.
            assert!(out.contains(r#"data-chipfield="performers" data-suggest="/api/performers""#));
            assert!(out.contains(r#"aria-controls="f-performers-suggestions""#));
            assert!(!out.contains("f-tags-suggestions"));
            assert_eq!(
                out.contains("data-cover-slot=\"preview\""),
                kind == Kind::Video
            );
            assert_eq!(out.contains("id=\"cover-img\""), kind == Kind::Video);
            assert!(out.contains("1:02:05"), "duration");
            assert!(out.contains("4.2 Mb/s"), "bit rate");
            assert!(out.contains("1920×1080"), "resolution");
            assert!(out.contains("29.97 fps"), "fps");
            assert!(out.contains("48 kHz"), "sample rate");
            assert!(out.contains("117.7 MiB"), "size");
        }
    }

    /// #88: every editor field is a Beer outlined field whose error output
    /// is the one `editor.js` fills (it marks the `.field` `invalid`), and
    /// the inputs keep Beer's outline open around the raised label.
    #[test]
    fn editor_fields_are_beer_fields() {
        let snap = hostile_snapshot(true);
        let out = render(Kind::Video, Some(&snap), true);
        for f in Field::ALL {
            let k = <&str>::from(f);
            assert!(
                out.contains(&format!(r#"<output class="invalid" id="e-{k}" data-error-for="{k}" role="alert" hidden>"#)),
                "{k}: {out}"
            );
        }
        assert_eq!(
            out.matches(r#"<div class="field label border"#).count(),
            Field::ALL.len()
        );
        assert!(
            out.contains(r#"<input class="active" id="f-title""#),
            "{out}"
        );
        assert!(
            out.contains(r#"<textarea class="active" id="f-description""#),
            "{out}"
        );
        // Lucide is gone from the page; icons are Material Symbols.
        assert!(!out.contains("<svg"), "{out}");
        assert!(out.contains(r#"<i aria-hidden="true">edit</i>"#), "{out}");
    }

    #[test]
    fn readonly_has_no_editor_and_escapes() {
        let snap = hostile_snapshot(true);
        let out = render(Kind::Video, Some(&snap), false);
        assert_safe(&out);
        assert!(!out.contains("meta-form"));
        assert!(!out.contains("editor.js"));
        assert!(out.contains("id=\"meta-view\""));
        assert!(out.contains("id=\"info-panel\""));
        assert!(!out.contains("edit-toggle"), "no pencil without editing");
        // A non-http(s) source is never turned into a link.
        assert!(!out.contains("href=\"javascript:"));
        // Performers and tags link to a search filtered to just them.
        assert!(
            out.contains(r#"href="/search?performer=P+%3Cscript%3E"#),
            "{out}"
        );
        assert!(out.contains(r#"href="/search?tag=plain""#), "{out}");
    }

    #[test]
    fn readonly_links_http_sources() {
        let mut snap = hostile_snapshot(false);
        snap.metadata.source = Some("https://example.com/a?b=1&c=\"2\"".into());
        let out = render(Kind::Photo, Some(&snap), false);
        assert!(out.contains("href=\"https://example.com/a?b=1&amp;c=&quot;2&quot;\""));
        assert!(out.contains("noopener"));
    }

    #[test]
    fn no_snapshot_renders_plain_viewer() {
        let out = render(Kind::Video, None, true);
        assert_safe(&out);
        assert!(!out.contains("itemlayout"));
        assert!(!out.contains("editor.js"));
        assert!(!out.contains("info-panel"));
        assert!(out.contains("class=\"viewer\""));
        assert!(!out.contains("Download"), "not for guests or strangers");
        assert!(!out.contains("Share link"));
        let user = Principal::bare(vaultauth::fixtures::user(1));
        let out = VIEWER.sync_scope(user, || render(Kind::Video, None, true));
        assert!(out.contains(r#"href="/download/pro/S/n%20"#), "{out}");
        assert!(out.contains(r#"href="/share/pro/S/n%20"#));
    }

    #[test]
    fn the_share_page_shows_the_link_and_escapes() {
        let out = share("pro/S/<x>.mp4", "<x>.mp4", "/file/a?exp=1&u=2&sig=3", 7).into_string();
        assert_safe(&out);
        assert!(
            out.contains(r#"href="/file/a?exp=1&amp;u=2&amp;sig=3""#),
            "{out}"
        );
        assert!(out.contains("for 7 days"));
        assert!(out.contains(&assets::url("share.js")));
        let one = share("a.mp4", "a.mp4", "/file/a", 1).into_string();
        assert!(one.contains("for 1 day."), "{one}");
    }

    fn render_meta(rel: &str, meta: ItemMeta<'_>) -> String {
        item(&Item {
            rel,
            name: rel.rsplit('/').next().unwrap(),
            kind: Kind::Video,
            size: 10,
            related: &[],
            history: &HashMap::new(),
            reasons: None,
            meta,
            editable: true,
            deletable: false,
            sidecar: false,
            user_bar: html! {},
        })
        .into_string()
    }

    #[test]
    fn pending_and_unreadable_never_offer_the_editor() {
        let rel = format!("amateur/Jane {HOSTILE}/Beach/clip.mp4");
        let out = render_meta(&rel, ItemMeta::Pending);
        assert_safe(&out);
        assert!(out.contains("data-meta=\"pending\""));
        assert!(out.contains("Metadata pending"));
        assert!(!out.contains("meta-form") && !out.contains("editor.js"));
        assert!(out.contains("class=\"viewer\""));

        let why = format!("cannot read file: {HOSTILE}");
        let out = render_meta(&rel, ItemMeta::Unreadable(&why));
        assert_safe(&out);
        assert!(out.contains("data-meta=\"unreadable\""));
        assert!(out.contains("cannot read file: &lt;script&gt;"));
        assert!(!out.contains("meta-form"));
    }

    #[test]
    fn the_head_shows_path_derived_performer_studios_and_collections() {
        let out = render_meta("amateur/Jane Doe/Beach/Day 2/clip.mp4", ItemMeta::Pending);
        assert!(
            out.contains(r#"href="/search?performer=Jane+Doe""#),
            "{out}"
        );
        assert!(out.contains("Collection: "));
        assert!(
            out.contains(
                r#"href="/amateur/Jane%20Doe/Beach/Day%202" title="Collection">Day 2</a>"#
            ),
            "{out}"
        );

        let mut snap = hostile_snapshot(true);
        snap.metadata.performers = vec!["Ann".into()];
        let out = render_meta(
            "pro/Big Studio/Sub/clip.mp4",
            ItemMeta::Ready {
                snapshot: &snap,
                etag: "1-1",
            },
        );
        assert!(out.contains("Studio: "));
        assert!(
            out.contains(r#"title="Studio">Big Studio</a><span class="chainsep" aria-hidden="true">›</span><a"#),
            "{out}"
        );
        assert!(out.contains(r#"href="/pro/Big%20Studio/Sub" title="Studio">Sub</a>"#));
        assert!(
            out.contains(r#"id="edit-toggle""#),
            "the pencil opens the editor"
        );
        // Folder-derived values never reach the editor, which edits the file.
        assert!(!out.contains("value=\"Big Studio\""));
    }

    #[test]
    fn provenance_hint_only_when_not_the_write_target() {
        let mut snap = hostile_snapshot(false);
        snap.provenance.insert(Field::Title, "same".into());
        snap.write_targets.insert(Field::Title, "same".into());
        assert!(fallback_key(&snap, Field::Title).is_none());
        assert!(fallback_key(&snap, Field::Tags).is_some());
        let out = render(Kind::Photo, Some(&snap), true);
        assert!(out.contains("data-prov-for=\"title\" hidden"));
        assert!(out.contains("(fallback)"));
    }

    #[test]
    fn only_video_cards_get_a_preview() {
        let video = card(
            "/view/a",
            Some("pro/S/a b.mp4"),
            Some((1080, 1920)),
            "a",
            "",
            Mark::Video,
        )
        .into_string();
        assert!(video.contains(r#"data-shape="1080 / 1920""#), "{video}");
        assert!(
            video.contains(r#"data-preview="/preview/pro/S/a%20b.mp4""#),
            "{video}"
        );
        assert!(video.contains(r#"data-thumb="/thumb/pro/S/a%20b.mp4""#));
        assert!(video.contains("<noscript>"), "JPEG without JavaScript");
        let photo = card("/view/p", Some("pro/S/p.jpg"), None, "p", "", Mark::None).into_string();
        assert!(!photo.contains("data-shape"), "{photo}");
        assert!(!photo.contains("data-preview"), "{photo}");
        assert!(photo.contains(r#"src="/thumb/pro/S/p.jpg""#), "{photo}");
        let empty = card("/view/v", None, None, "v", "", Mark::Video).into_string();
        assert!(!empty.contains("data-preview"), "{empty}");
    }

    #[test]
    fn cover_info_line_names_the_type_and_size() {
        assert_eq!(
            cover_info_line(&CoverInfo {
                mime: "image/webp".into(),
                animated: false,
                bytes: 500,
                width: None,
                height: None
            }),
            "image/webp · animated: no · 500 B"
        );
    }
}
