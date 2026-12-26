# HTTP

The server is axum on hyper ([`src/server.rs`](../src/server.rs)), with a
30-second limit on reading request headers and a 10-second drain on shutdown.
Pages are rendered on the server with maud ([`src/views.rs`](../src/views.rs));
the small scripts in `static/` add infinite scroll, the editor, the status
panel and so on. Search is plain `GET` forms, so it works without them.

The router is built in `router()` in [`src/main.rs`](../src/main.rs).

## A request's way through

Layers run outside in. Each one can answer on its own and stop the request
there.

```mermaid
flowchart TD
    req(["Request"]) --> trace["TraceLayer<br/>a span per request, latency"]
    trace --> panic["CatchPanicLayer<br/>a panic answers 500"]
    panic --> headers["Response headers<br/>nosniff, CSP, X-Robots-Tag"]
    headers --> host["security::host_guard<br/>421 for an unknown Host"]
    host --> identify["limits::identify<br/>the real client, via TRUSTED_PROXIES"]
    identify --> csrf["vaultauth CsrfLayer<br/>refuses cross-site writes"]
    csrf --> who["vaultauth identify<br/>Stranger, Guest or User"]
    who --> guard["limits::guard<br/>429 over the limit, pacing for streams"]
    guard --> principal["http::access::principal<br/>who, and which sections they see"]
    principal --> gate["The route group's gate"]
    gate --> handler["Handler"]
```

* **`host_guard`** ([`src/security.rs`](../src/security.rs)) stops DNS
  rebinding: a hostile page that points its own domain at the server can talk
  to it same-origin, but can't fake the `Host` header. Only IP literals,
  `localhost`, `*.localhost` and `ALLOWED_HOSTS` are accepted.
* **`limits::identify`** works out the client once, so the rate limits, login
  throttling and the loopback-only first-admin link all see the real client
  behind a trusted proxy.
* **CSRF**: `tower-http`'s `CsrfLayer`, applied by `vaultauth`, refuses every
  non-`GET` request that is cross-site by `Sec-Fetch-Site`, or else by
  `Origin` against `Host`. A request with an
  [app token](auth.md#app-tokens) skips it.
* **CORS** (`security::cors`, just inside the `Host` guard): only requests
  with an `Authorization` header, and preflights, get CORS headers, for any
  origin and without credentials. What a browser gets with its cookies stays
  unreadable to other sites.
* **`principal`** turns vaultauth's `Identity` into the app's `Principal`:
  who is asking, their username, and the set of sections they may see.

## Route groups

Every route belongs to exactly one group of
[`http::access::Routes`](../src/http/access.rs), and each group has one gate.
A route can't be added without choosing who may reach it.

| Group | Who | Everyone else gets | Errors as |
|---|---|---|---|
| `public` | Anyone: assets, `robots.txt`, and vaultauth's pages, which decide for themselves | | HTML |
| `pages` | Guests and users | Strangers are redirected to `/login` | HTML |
| `media` | Guests and users, or a stranger with a valid signed link to that file | Redirect to `/login` | HTML |
| `api` | Guests and users | 401 | JSON |
| `admin_pages` | Admins | 404 (strangers: redirect) | HTML |
| `admin_api` | Admins | 404 (strangers: 401) | JSON |

Modules hand their routes over as a `Routes` value (`meta::api::routes`,
`userdata::http::routes`, `search::http::routes`, `sections::routes`, `trash::routes`,
`tasks::api::routes`) and `main.rs` merges them, then calls `Routes::build`.
`vaultauth` serves its own pages (login, setup, account, users, passes) and
refuses its admin pages to non-admins itself.

### Every route

| Group | Routes |
|---|---|
| `public` | `/robots.txt`, static assets, and every vaultauth route: `/login`, `/logout`, `/setup/{token}`, `/pass`, `/pass.js`, `/account/…`, `/admin/users/…`, `/admin/passes/…` (vaultauth checks those itself) |
| `pages` | `/` (For you), `/for-you/videos`, `/for-you/photos`, `/{section}`, `/{section}/{*path}`, `/view/{*path}`, `/download/{*path}`, `/share/{*path}`, `/cover/{*path}`, `/cover-preview/{*path}`, `/search`, `/liked`, `/me/log`, `/me/history`, `/account/preferences` |
| `media` | `/file/{*path}`, `/thumb/{*path}`, `/preview/{*path}` |
| `api` | `/api/meta/{*path}`, `/api/cover-stage…`, `/api/cover-generate/…`, `/api/performers`, `/search/facets`, `/api/rating`, `/api/came…`, `/api/watch`, `/api/history/…`, and [`/api/v1/…`](api.md) |
| `admin_pages` | `/admin/sections`, `/admin/delete`, `/admin/trash`, `/admin/trash/restore`, `/admin/trash/purge`, `/admin/trash/empty` |
| `admin_api` | `/api/status`, `/api/status/events`, `/api/tasks/{id}/run` |

**Library paths.** A path in a URL (`/view/films/Studio/clip.mp4`) is read
through the `LibPath` extractor, which checks every segment (no empty,
dot-prefixed, `\` or NUL segments) and answers **404** for a path in a section
the principal may not see. Hidden things are always 404, never 403, so their
existence doesn't leak. Symlinks inside the library are followed on purpose.

**Writes that say what they touch.** Per-user routes (`/api/rating`,
`/api/came`, `/api/watch`, …) take the file in the request body, never the
URL, so the request log, which records method and path, can't say who rated or
logged what.

**No secrets in the request log.** The request span logs `/setup/…` and
`/pass/…` without what follows (a setup token, or a guest pass secret in a
link from before SEC-8). Guest pass links keep the secret in the fragment
(`/pass#<id>.<secret>`), which never reaches the server's request line.

## Errors

A handler returns `Result<_, AppError>` ([`src/http/reply.rs`](../src/http/reply.rs)).
An error answers as JSON, `{ "error": "…", "field": "date" | null }`, with
its status; the page groups turn it into an HTML page. Server errors are
logged once, there. Blocking work goes through `reply::blocking`, which runs
it off the async runtime.

## Static files

App files (`static/*.js`, `*.css`, the logo) are compiled into the binary and
served from one table ([`src/http/assets.rs`](../src/http/assets.rs)). Each
is served at `/static/<version>/<file>` (`assets::url`), where the version
is a hash of all app files, so every build moves every URL and all of them are
`immutable`: a browser or a proxy in front (Cloudflare rewrites browser cache
headers) can never mix the stylesheet of one build with the scripts of
another. Modules import each other relatively (`./scroll.js`) to stay in the
same version. Vendored Beer CSS and its icon font
([`src/beer.rs`](../src/beer.rs)) have their own version in their URL and are
`immutable` too. Every file also has an ETag.

## Serving media

`/file` and `/download` serve the file with HTTP ranges, so video seeks. `/thumb`
and `/preview` serve the still and the animated preview, making them on first
request (see [Background work](background-work.md#thumbnails)). `/cover` and
`/cover-preview` serve the pictures stored in a video.

## Rate limits and pacing

[`src/limits`](../src/limits/mod.rs) limits guests and strangers; logged-in
users and local, unforwarded requests are exempt.

```mermaid
flowchart LR
    req["Request from a<br/>limited client"] --> client{"per-client<br/>bucket"}
    client -- spent --> r429["429 + Retry-After"]
    client -- ok --> global{"global<br/>bucket"}
    global -- spent --> r429
    global -- ok --> stream{"a file stream?"}
    stream -- no --> handler["Handler"]
    stream -- yes --> paced["Paced body:<br/>full speed for the burst,<br/>then bit rate × factor,<br/>under the ceiling"]
```

A client is an IP address, or a /64 for IPv6. Addresses are kept in memory
only, dropped once a client is idle, and never logged. A limited request
carries a `Paced` extension that the file handlers use to pace the body
([`limits/pacing.rs`](../src/limits/pacing.rs)); a client over its stream
count loses its oldest stream.

## Tests

[`src/route_tests`](../src/route_tests.rs) drives the real router with
`vaulttest::Req` against a temporary library: access for each kind of visitor,
the guards and headers, limits, media and signed links, user data, For you and
more. When you add a route, add it to the access tests.
