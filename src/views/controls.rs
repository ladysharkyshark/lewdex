//! Form controls and links that the browse, search and For you pages share.

use maud::{Html, html};

use crate::beer;
use crate::index::{Direction, SortBy};

/// A Beer select with a floating label. `options` are `(value, label,
/// selected)`. `data-autosubmit` lets `static/search.js` submit the form on
/// a change; `static/browse.js` listens on its whole form instead.
pub fn select<'a>(
    id: &str,
    name: &str,
    label: &str,
    options: impl IntoIterator<Item = (&'a str, &'a str, bool)>,
) -> Html {
    html! {
        div.field.label.suffix.border.small {
            select id=(id) name=(name) data-autosubmit {
                @for (value, text, selected) in options {
                    option value=(value) selected[selected] { (text) }
                }
            }
            label for=(id) { (label) }
            (beer::icon("arrow_drop_down"))
        }
    }
}

pub fn sort_select(id: &str, choices: &[SortBy], current: SortBy) -> Html {
    let options = choices
        .iter()
        .map(|&s| (<&str>::from(s), s.label(), s == current));
    select(id, "sort", "Sort by", options)
}

pub fn direction_select(id: &str, current: Direction) -> Html {
    select(
        id,
        "dir",
        "Order",
        [
            ("asc", "Ascending", current == Direction::Asc),
            ("desc", "Descending", current == Direction::Desc),
        ],
    )
}

/// The link to the next page. `static/scroll.js` follows it as the viewer
/// nears the end; without JavaScript it is a plain link.
pub fn load_more(href: &str) -> Html {
    html! { a.more.button.border data-next href=(href) { "Load more" } }
}
