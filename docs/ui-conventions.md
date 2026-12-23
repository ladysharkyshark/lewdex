# UI conventions

The web UI is server-rendered HTML (maud, `src/views.rs` and the page modules)
plus small vanilla JS files in `static/`, styled by
[Beer CSS](https://www.beercss.com) (Material Design 3). There is no frontend
build step and nothing is loaded from another site. This page says which Beer
element and helpers to reach for, so a new screen looks like the others
(#84).

Beer's own docs for 5.0.3, the version we pin:
<https://github.com/beercss/beercss/tree/v5.0.3/docs>.

## Files

| File | What it holds |
|---|---|
| `static/vendor/beercss/` | Beer CSS 5.0.3 and the Material Symbols Outlined font, vendored (see its `VERSION.md`; one recorded edit removes CDN font fallbacks). `src/beer.rs` serves them at a versioned URL with an immutable cache. |
| `static/style.css` | Everything ours that every page shares: dark-mode and reduced-motion settings, layout, and the few extensions of Beer components. |
| `static/search.css` | The search page only. |

Every page loads Beer first, then `style.css` (`views::page_full`). A page
with more CSS adds it through `page_with`'s `head`.

## Rules

- **Beer before custom CSS.** Use a Beer element or helper when one fits.
  Write CSS only for layout Beer has no helper for, or to fix a Beer
  behaviour, and say why in a comment beside the rule.
- **Colours are Beer tokens**: `--primary`, `--on-primary`,
  `--primary-container`, `--secondary-container`, `--surface`,
  `--surface-container(-low|-high|-highest)`, `--on-surface`,
  `--on-surface-variant`, `--outline`, `--outline-variant`, `--error`, and so
  on. Never write a hex colour, except black or white over a picture or video
  (thumbnail badges, the player background), and the token sets themselves.
  Then both themes and the palette apply everywhere. Colour helpers (`.primary`,
  `.error-text`, `.secondary-container`, …) are `!important` in Beer, so
  don't give our own classes those names.
- **Light and dark follow the device.** Beer switches only by `body.dark` or
  its JavaScript, which we don't load, so `style.css` sets the dark tokens
  under `prefers-color-scheme: dark`. Don't add a theme toggle
  without a decision (#84 left user-picked colours out).
- **Motion:** Beer times its transitions with `--speed1..4`, which
  `style.css` sets to 0 under `prefers-reduced-motion: reduce`. Our own
  animations get the same media query.
- **No Beer JS.** Everything must work with plain HTML, CSS and our own
  modules. Reach for the `popover` attribute before writing JS for a
  menu, dialog or panel.
- **Every page works without JavaScript** where it did before. JS only adds
  to the page (infinite scroll, the editor, live task status).

## Palette and logo

The palette is "Latex + forest" (#93): Material 3 tokens from seed
`#1f5a3a`, generated with material-color-utilities, with pure-grey neutrals
so surfaces and backgrounds carry no tint, and green for primary actions,
selection and focus. Both sets sit at the top of `static/style.css`; change
the palette by regenerating both, never by editing single tokens.

The logo, `static/logo.svg`, is the favicon and sits beside the wordmark in
the menu bar. It is black and white on purpose and doesn't follow the accent
colour, so it carries its own light and dark colours (taken from the
palette's neutrals) in a `prefers-color-scheme` rule inside the file.

## Icons

Material Symbols Outlined, through `beer::icon("name")`, which renders
`<i aria-hidden="true">name</i>`. Names are the ligatures from
<https://fonts.google.com/icons>. The icon is decorative: the button or link
around it carries the accessible name (`aria-label` and `title` on icon-only
controls). Use `i.small`, `i.large` or `i.extra` for other sizes. JS that
builds an icon creates the same `<i>` with the name as its text. There are no
inline SVG icons.

## Components

| Need | Markup |
|---|---|
| Page shell | `body > header.fixed.surface-container#top > nav.topbar` (menu bar), then one `main`, then `footer.version` (version and commit, from `views::page_full`). Our `main` is capped at 1400 px and centred. |
| Icon-only button or link | `button.circle.transparent` / `a.button.circle.transparent`. Use `.fill` for the tonal one under the player (download, share, "I came"). |
| Main action | plain `button` (filled primary). |
| Other actions | `button.border` / `a.button.border`. Add `.small` in dense rows (list rows, cover tools). For a destructive action add `.error-text`, or `.error-border.error-text` when it stands alone. |
| Button with icon and text | `button.border { (beer::icon("logout")) span { "Log out" } }`. |
| Segmented choice | `nav.group.connected` holding `button`s or `label.button`s, with `.left-round` / `.no-round` / `.right-round` on the ends. |
| Text field, select | `div.field.label.border` holding `input`/`select`, then `label`. Add `.small` in toolbars, and `.suffix` for selects (the arrow). Put `label.active` on fields whose label must always stay up. An invalid field gets `.invalid` and a `p.error-text` under it. |
| Search field | `div.field.round.fill.small.prefix` holding the search icon and an `input`. |
| Chips | `a.chip` for filters and links (`.secondary-container` when selected); `button.chip` for removable picks; chip lists are `ul.chipset` of `li > a.chip`. |
| Card | `article.border` (panels: Details, account) or `article.card.no-padding` for media cards. |
| Card grid | `div.grid` with each card `.s12.m4.l3`. A page of several grids (For you) gives each a `section` with an `h2`. Under `body.masonry` (the `layout` cookie, #189) the same grid becomes masonry through `style.css` and `static/masonry.js`, so a new card grid needs nothing extra. A video the viewer has started or watched to the end gets a part-filled circle or a check mark in its picture's top right corner (`views::Mark`, `.started-mark`, `.watched-mark`). Pictures are cropped by CSS (`object-fit: cover`), never by the server. |
| List of rows | `ul.list.border`, where each `li` holds an optional `i`, a `div.max` with the text, then the row's buttons. |
| Menu | `menu.no-wrap` opened by `popover` + `popovertarget`, not Beer's `:focus-within`, because Safari doesn't focus a tapped button. Hide it while closed with `menu.x:not(:popover-open) { display: none }`, as `.account-menu` does. A suggestion list under a field is a `menu` that our JS shows with `.active`, and its field gets `data-ui=""` so Beer's `:focus-within` rule leaves it alone (the search page's facet pickers). |
| Dialog or panel | `dialog popover` with `popovertarget` on the trigger (the confirm dialogs in `vaultauth`, the tasks panel). |
| Progress | `progress` (bar), `progress.circle` (spinner). |
| Toasts | `div.toasts` live region; each `.toast` is shaped like Beer's snackbar, and `.toast.error` uses Beer's error colours. |
| Row of things | `div.row` / `nav` (flex, 1rem gap); `.max` for the part that takes the rest; `.right-align` for form buttons; `.tiny-space` / `.small-space` for tighter gaps. |
| Headings | `h1` for the page title; `h2` is our small upper-case section heading (`style.css`), or use Beer's `.h6`-style classes where a section needs a bigger one. |
| Secondary text | `.small-text`, or colour `--on-surface-variant`. |
| Inline link in text | `a.link` (Beer colours it; we underline it). |

## Beer behaviours to know

- Beer adds a top margin to most blocks that follow a sibling (`p`, `h1`–`h6`,
  `form`, `nav`, `article`, …), through a selector too specific to override
  plainly. Lay out a container with `gap` and turn those margins off inside
  it, as the video page does, rather than fighting each margin.
- `main` clips overflow (`overflow: clip`); `position: sticky` inside it still
  works.
- Beer's `.grid` is a 12-column grid whose children span one column unless
  given `s*`/`m*`/`l*` classes.
- Class names Beer already uses (`.grid`, `.badge`, `.chip`, `.field`,
  `.group`, `.top`, `.small`, `.error`, `.secondary`, `.link`, `.active`, …)
  mean Beer's thing: don't reuse them for something else.

## Checking a change

CI has no browser. For layout changes, run the server on a small library and
look at it with the preinstalled Playwright/Chromium at about 390, 720, 900
and 1280 px wide, in light and dark (`emulateMedia({ colorScheme })`), and
check that the browser makes no request to another host and logs no console
errors.
