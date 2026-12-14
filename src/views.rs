//! HTML templates (maud). Every dynamic value goes through maud's escaping;
//! URLs are built with `url()` so names containing spaces, `#`, `?` etc. survive.

use maud::{DOCTYPE, Html, html};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use crate::library::{AMATEUR, DirEntry, FileEntry, Kind, PRO, Stats};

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

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

fn section_label(s: &str) -> &str {
    match s {
        PRO => "Pro",
        AMATEUR => "Amateur",
        other => other,
    }
}

pub fn page(title: &str, body: Html) -> Html {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                // Standard adult-content label so parental-control software can filter the site.
                meta name="rating" content="RTA-5042-1996-1400-1577-RTA";
                title { (title) " · MediaVault" }
                link rel="stylesheet" href="/static/style.css";
            }
            body {
                header.top {
                    a.brand href="/" { "MediaVault" }
                    nav {
                        a href="/pro" { "Pro" }
                        a href="/amateur" { "Amateur" }
                    }
                }
                main { (body) }
            }
        }
    }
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

pub fn home(pro: &Stats, amateur: &Stats) -> Html {
    page(
        "Home",
        html! {
            div.tiles {
                a.tile href="/pro" {
                    h2 { "Pro" }
                    p { "Browse studio releases by studio and sub-studio." }
                    span.stat { (pro.items) " items · " (pro.groups) " studios" }
                }
                a.tile href="/amateur" {
                    h2 { "Amateur" }
                    p { "Photos and videos grouped by the person featured." }
                    span.stat { (amateur.items) " items · " (amateur.groups) " people" }
                }
            }
        },
    )
}

/// `tail` is the current item (a file); without it the last folder is current.
fn crumbs(rel: &str, tail: Option<&str>) -> Html {
    let parts: Vec<&str> = rel.split('/').collect();
    html! {
        nav.crumbs {
            a href="/" { "Home" }
            @for (i, part) in parts.iter().enumerate() {
                span.sep { "/" }
                @let label: &str = if i == 0 { section_label(part) } else { part };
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

fn card(href: &str, thumb_rel: Option<&str>, title: &str, sub: &str, video: bool) -> Html {
    html! {
        a.card href=(href) {
            div.thumb {
                @if let Some(rel) = thumb_rel {
                    // A failed thumbnail just leaves the striped placeholder showing.
                    img src=(url("/thumb", rel)) loading="lazy" alt="";
                }
                @if video { span.badge { "VIDEO" } }
            }
            div.meta {
                div.title title=(title) { (title) }
                div.sub { (sub) }
            }
        }
    }
}

pub struct Browse<'a> {
    /// Folder being shown, relative to the media root (e.g. `pro/Studio/Sub`).
    pub rel: &'a str,
    pub dirs: &'a [DirEntry],
    /// Files after the kind filter has been applied.
    pub files: &'a [FileEntry],
    pub n_videos: usize,
    pub n_photos: usize,
    pub filter: Option<Kind>,
}

pub fn browse(b: &Browse) -> Html {
    let depth = b.rel.split('/').count();
    let is_pro = b.rel.split('/').next() == Some(PRO);
    let title = if depth == 1 {
        section_label(b.rel)
    } else {
        b.rel.rsplit('/').next().unwrap_or(b.rel)
    };
    let dirs_heading = match (is_pro, depth == 1) {
        (true, true) => "Studios",
        (true, false) => "Sub-studios",
        (false, true) => "People",
        (false, false) => "Collections",
    };
    let has_files = b.n_videos + b.n_photos > 0;

    page(
        title,
        html! {
            (crumbs(b.rel, None))
            h1 { (title) }

            @if !b.dirs.is_empty() {
                section.group {
                    h2 { (dirs_heading) }
                    div.grid {
                        @for d in b.dirs {
                            (card(&url("", &d.rel), d.cover.as_deref(), &d.name, &format!("{} items", d.count), false))
                        }
                    }
                }
            }

            @if has_files {
                section.group {
                    div.groupbar {
                        h2 { "Content" }
                        div.chips {
                            a.chip.active[b.filter.is_none()] href="?" { "All (" (b.n_videos + b.n_photos) ")" }
                            a.chip.active[b.filter == Some(Kind::Video)] href="?kind=video" { "Videos (" (b.n_videos) ")" }
                            a.chip.active[b.filter == Some(Kind::Photo)] href="?kind=photo" { "Photos (" (b.n_photos) ")" }
                        }
                    }
                    div.grid {
                        @for f in b.files {
                            (card(
                                &url("/view", &f.rel),
                                Some(&f.rel),
                                &f.name,
                                &format!("{} · {}", f.kind.label(), human(f.size)),
                                f.kind == Kind::Video,
                            ))
                        }
                    }
                }
            }

            @if b.dirs.is_empty() && !has_files {
                p.empty { "Nothing here yet — add files to this folder on disk." }
            }
        },
    )
}

pub struct Item<'a> {
    pub rel: &'a str,
    pub name: &'a str,
    pub kind: Kind,
    pub size: u64,
    pub prev: Option<&'a FileEntry>,
    pub next: Option<&'a FileEntry>,
}

pub fn item(i: &Item) -> Html {
    let parent = i.rel.rsplit_once('/').map_or("", |(p, _)| p);
    let file_url = url("/file", i.rel);
    page(
        i.name,
        html! {
            (crumbs(parent, Some(i.name)))
            div.viewer {
                @match i.kind {
                    Kind::Video => {
                        video controls preload="metadata" poster=(url("/thumb", i.rel)) src=(file_url) {
                            "This browser can't play this format. Use the download button instead."
                        }
                    }
                    Kind::Photo => {
                        a href=(file_url) { img src=(file_url) alt=(i.name); }
                    }
                }
            }
            div.actions {
                a.btn href=(url("/download", i.rel)) { "Download" }
                span.fileinfo { (i.kind.label()) " · " (human(i.size)) " · " (i.name) }
            }
            div.pager {
                span {
                    @if let Some(p) = i.prev { a href=(url("/view", &p.rel)) { "← " (p.name) } }
                }
                span {
                    @if let Some(n) = i.next { a href=(url("/view", &n.rel)) { (n.name) " →" } }
                }
            }
        },
    )
}
