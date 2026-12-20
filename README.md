# PornVault

A small Rust (axum + maud) site for serving a porn library you manage yourself.
No uploads, no database: **the folder layout is the catalogue**.

```
media/
  films/section.toml                         type = "pro"
  films/<Studio>/<Sub-studio>/.../<file>     studios nest to any depth
  people/section.toml                        type = "amateur"
  people/<Person>/<Collection>/.../<file>    one folder per person
```

Each top-level folder with a `section.toml` is a **section** (see
[Sections](#sections)); any other top-level folder, and any file straight in
`MEDIA_ROOT`, is ignored.

Photos (`jpg jpeg png webp gif avif bmp`) and videos
(`mp4 m4v webm mkv mov avi wmv mpg mpeg`) are picked up automatically; other
files and anything starting with `.` are ignored and never served. Folders with
no media are hidden.

## Run

Needs `ffmpeg` and `ffprobe` on `PATH` for video and AVIF thumbnails
(ffmpeg 8.1 or newer for rotated and tiled AVIFs).

```sh
cargo run --release
# → http://127.0.0.1:3000
```

or `nix run` (the flake pins the toolchain and an ffmpeg).
`pornvault settings` lists the variables below, with their defaults;
`pornvault --help` lists the commands.

| Variable     | Default          | Meaning                                  |
|--------------|------------------|------------------------------------------|
| `MEDIA_ROOT` | `./media`        | Library root, created if missing. Only its folders with a `section.toml` are served (see [Sections](#sections)) |
| `CACHE_DIR`  | `./cache`        | Thumbnails live in `<CACHE_DIR>/thumbs`, metadata snapshots in `<CACHE_DIR>/meta`; both are pruned hourly to what the library still holds |
| `STATE_DIR`  | `./state`        | What can't be rebuilt from the media (accounts, guest passes, section visibility, ratings). Created with mode `0700`, files `0600`, written atomically; locked while the server runs. Must not be inside `CACHE_DIR` or `MEDIA_ROOT` (or contain them): the server refuses to start. Back it up |
| `RATING_MIN_VOTES` | `3` | Votes a video needs before its like and dislike totals are shown (admins always see them). Keeps one person's vote from showing when only a few people use the server. `0` shows totals always |
| `RESUME_MIN_PCT` | `5` | Watch history: a video stopped before this percentage isn't recorded and gets no resume spot (Jellyfin's default) |
| `RESUME_MAX_PCT` | `90` | Watch history: a video stopped at or past this percentage is marked watched and its resume spot cleared |
| `RESUME_MIN_SECS` | `300` | Watch history: videos shorter than this many seconds never get a resume spot |
| `BIND`       | `127.0.0.1:3000` | Listen address                           |
| `ALLOWED_HOSTS` | (none)        | Comma-separated host names the server answers to, besides IP addresses and `localhost` (e.g. `vault.home.arpa`) |
| `THUMB_SIZE` | `480`             | Still thumbnails, in pixels: photos and covers fit within a square this size (never upscaled), frames from videos are this wide. 16 to 4096 |
| `PREVIEW_SIZE` | `480x300`       | Animated video previews, `WIDTHxHEIGHT` (both even, 16 to 4096); a bare width gives the grid's 16:10. Frames are scaled to fill and centre-cropped. A preview embedded in a file is served as it is |
| `THUMB_JOBS` | number of CPUs  | Still thumbnails ffmpeg makes at once |
| `PREVIEW_JOBS` | half the CPUs  | Animated previews ffmpeg makes at once (at least 1) |
| `FFMPEG` / `FFPROBE` | `ffmpeg` / `ffprobe` | The programs to run, looked up on `PATH` unless a path is given |
| `SIMFEAT_JOBS` | `1`             | How many files the "Similarity features" pass decodes at once. It shares the still-thumbnail ffmpeg slots at background priority, so thumbnails someone is looking at always go first |
| `EMBEDDED_THUMBS` | `1`         | Use cover art embedded in videos as the thumbnail; `0`/`false`/`no`/`off` always generates a frame |
| `EDITING`    | `on`             | `off` turns metadata editing off for everyone; when on, only admins edit |
| `SESSION_TTL` | `30d`           | A login ends after this long without a request (`90m`, `48h`, `30d`; a bare number is refused) |
| `SETUP_LINK_TTL` | `48h`        | How long a one-time setup link (new account or password reset) works |
| `PASSWORD_LOGIN` | `all`        | Who may log in with a password: `all`, `admins` or `off` |
| `GUEST_PASS_DEFAULT` | `14d`    | Lifetime pre-filled when an admin makes a guest pass |
| `GUEST_PASS_MIN` / `GUEST_PASS_MAX` | `1h` / `90d` | Bounds on a guest pass's lifetime; anything outside is brought within |
| `MEDIA_LINK_TTL` | `7d`         | How long a signed media link (the "Share link" button) works |
| `NEW_SECTION_VISIBILITY` | `admins` | Who may see a section the first time the server sees it: `guests`, `users` or `admins` |
| `REFLINK`    | `1`              | Try a reflink (instant copy-on-write clone) when staging an edit; `0`/`false`/`no`/`off` always copies |
| `SIDECAR_STILLS` | `1`          | Treat an image with a video's file name (`clip.jpg` beside `clip.mp4`) as that video's still, hidden from the library; `0`/`false`/`no`/`off` lists it as a photo |

A setting that is set but can't be used, such as `REFLINK=maybe` or a duration
without a unit (`SESSION_TTL=30`), stops the server at startup with an error
naming the variable. Switches take `on`/`off`, `1`/`0`, `true`/`false` or
`yes`/`no`; durations take a unit (`500ms`, `90s`, `15m`, `48h`, `30d`, `1h 30m`).

Changing `THUMB_SIZE` or `PREVIEW_SIZE` makes new thumbnails as they are next
viewed (or all at once with "Generate all thumbnails" in the status panel); the
old ones are shown until then, and the hourly cache cleanup removes them.

Logging uses `RUST_LOG` (default: `pornvault=info,vaultauth=info,statedir=info`). For detailed diagnostics,
run `RUST_LOG=pornvault=debug cargo run`; use `pornvault=trace` for cache hits,
or `pornvault=warn` for warnings and errors only. You can add crate-specific
directives, e.g. `RUST_LOG=pornvault=debug,tower_http=warn`.
Debug logs may include local media paths and filenames; keep logs private.

It binds to localhost by default.

Requests for any host name other than an IP address, `localhost`, `*.localhost`
or a name in `ALLOWED_HOSTS` are refused with 421. That stops DNS rebinding: a
web page pointing its own domain at your machine to use the app from your
browser. If you reach the server by a name (a LAN hostname, a reverse proxy
that passes `Host` through), list that name in `ALLOWED_HOSTS`. Every response
also carries `X-Content-Type-Options: nosniff`,
`Content-Security-Policy: frame-ancestors 'none'` (no framing by other sites)
and `X-Robots-Tag: noindex, nofollow, noarchive`; `/robots.txt` disallows
everything.

## Docker

Each GitHub release `vX.Y.Z` publishes an image built by the flake
(`nix build .#image`, see `.github/workflows/release.yml`) to
`ghcr.io/ladysharkyshark/pornvault`, tagged `X.Y.Z` and `latest`
(pre-releases only get `X.Y.Z`). The package is private like the repository,
so log in once on the server with a token that has `read:packages`:
`docker login ghcr.io`. To try a local build instead:
`docker load < $(nix build .#image --print-out-paths)`.

The image runs `pornvault serve` as uid/gid `1000:1000`, listening on port
3000, with `MEDIA_ROOT=/media`, `CACHE_DIR=/cache` and `STATE_DIR=/state`.
The process needs to read and write all three (metadata edits write into
the media files), so mount host folders owned by the user it runs as, and
set `user:` if that isn't 1000.

```yaml
# compose.yaml
services:
  pornvault:
    image: ghcr.io/ladysharkyshark/pornvault:latest
    restart: unless-stopped
    user: "1000:1000"
    environment:
      ALLOWED_HOSTS: vault.example.org  # the name the proxy passes through
      TRUSTED_PROXIES: 172.16.0.0/12    # the proxy's Docker network
    volumes:
      - /srv/media:/media
      - ./cache:/cache
      - ./state:/state                  # back this up
    networks: [proxy]

networks:
  proxy:
    external: true
```

Behind a reverse proxy the first-admin `/setup` link can't be used (it only
works from loopback), so make the first admin before the first start:

```sh
docker compose run --rm -it pornvault create-admin <username>
docker compose up -d
```

Any other setting goes in `environment:`; `docker compose run --rm pornvault
settings` lists them.

## Sections

The library is split into sections, one per top-level folder of `MEDIA_ROOT`
that holds a `section.toml`:

```toml
# MEDIA_ROOT/films/section.toml
type = "pro"     # how the folders inside are read: "pro" or "amateur"
name = "Films"   # shown in the menu bar, the crumbs and the section's title
icon = "movie"   # the menu bar icon: a Material Symbols name
```

All three keys are required, and any other key is an error (so a typo isn't
silently ignored).

* `type = "pro"`: `<Studio>/<Sub-studio>/…/<file>`. Each folder is a studio
  nested in the one above; a file's studios are shown under it and searchable.
* `type = "amateur"`: `<Person>/<Collection>/…/<file>`. The first folder is a
  person, counted as a performer of every file in it; the folders below are
  collections.

The folder's name is the section's URL (`/films/…`) and its key in
`STATE_DIR/sections.json` (who may see it, see [Accounts](#accounts)); the
`name` is only for display, so it can change freely. Renaming the folder makes
it a new section.

`icon` must be one of the names in `src/sections/material-symbols.txt`, a
best-effort list of the Material Symbols icons. It is sorted bytewise, which
the server relies on to look names up; regenerate it with:

```sh
curl -s https://fonts.google.com/metadata/icons \
  | sed '1d' \
  | jq -r '.icons[].name' \
  | LC_ALL=C sort -u > src/sections/material-symbols.txt
```

A top-level folder with no `section.toml`, or one that can't be read, doesn't
parse, has an empty `name` or an unknown `icon`, is logged as an error at
startup and ignored: it isn't scanned, served, listed or searchable, not even
for admins. Sections are read once at startup, so adding a section or changing
a `section.toml` takes a restart.

## Accounts

Everything but the login page needs a login. Accounts are made by an admin;
there is no sign-up. Two roles: **admins** edit metadata, run background tasks
and manage accounts; **users** browse and watch.

* **First admin.** With no accounts, the server logs a one-time link,
  `/setup/<token>`. Open it on the server's own machine (a request from
  loopback with no `X-Forwarded-For`/`Forwarded`/`X-Real-IP`, so not through a
  reverse proxy) and choose a username and password. The link is new on every
  start and stops working once an account exists.
  Where that isn't possible (a container, a remote server), stop the server
  and run `pornvault create-admin <username>` instead: it asks for the
  password twice and exits (`--password-stdin` reads one line from standard
  input). It is refused once an account exists.
* **More accounts** (`/admin/users`): an admin picks a username and a role and
  gets a one-time setup link (valid for `SETUP_LINK_TTL`) to send to the
  person, who chooses their own password. "New setup link" does the same for a
  forgotten password; the old password works until the link is used. Admins
  can also promote, demote and remove accounts; the last admin can't be
  removed or demoted.
* **Guest passes** (`/admin/passes`): an admin gives a pass a label and a
  lifetime and gets a link, `/pass/<id>/<secret>`, shown only then. Opening it
  sets a guest cookie that lasts until the pass expires. Guests browse,
  stream, search and read metadata, but can't download, edit, rate or see the
  task panel. Revoking a pass ends it for every browser that used it at once.
  Only the SHA-256 of each pass's secret is stored
  (`STATE_DIR/auth/passes.json`), and nothing about who used it.
* **Sharing one file**: on a file's page, users get "Share link", a signed
  link (HMAC-SHA256, key in `STATE_DIR/auth/link.key`) that lets anyone
  holding it fetch that one file, with its thumbnail and preview, without
  logging in, until `MEDIA_LINK_TTL` runs out. It dies early if its user is
  removed or can no longer see the file. Deleting `link.key` (then
  restarting) ends every shared link.
* **Your account** (`/account`): every session with its device ("Firefox on
  Linux"), when it logged in and when it was last seen, each with a log-out
  button, plus "Log out everywhere" and a password change (which logs out the
  other sessions).

**Sections.** Every section (see [Sections](#sections)) is visible to
`guests` (guest passes and accounts), `users` (accounts) or `admins`, set at
`/admin/sections` and kept in `STATE_DIR/sections.json`. A section the server
finds at startup for the first time gets `NEW_SECTION_VISIBILITY` (default
`admins`), so on
a fresh install, or after upgrading, only admins see anything until a section
is opened up. Anything in a section someone may not see answers 404, never 403,
and is left out of every listing: the home page, the header, search results,
facet counts and the performer list.

Passwords are hashed with Argon2id (`password-auth`). Failed logins are
slowed down per account and per client address (no delay for the first
three, then 1 s, doubling, up to 15 minutes; never a lockout), and an
unknown username looks exactly like a wrong password. The session cookie is
`HttpOnly`, `SameSite=Lax` and `Secure` (browsers still accept it on
`http://localhost`), its ID changes at every login, and sessions survive a
restart. A session ends after `SESSION_TTL` without a request.

`STATE_DIR/auth/users.json` holds, per account, a random ID, the username,
the role and the password hash. `STATE_DIR/auth/sessions.bin` and
`sessions.log` hold the live sessions: the SHA-256 of each session cookie,
the account ID, a coarse device label ("Firefox on Linux"), and when it
started and was last used. Setup links are stored only as SHA-256 hashes. No email
or other personal data is kept, and per-user data elsewhere is keyed by the
random ID only.

## Request and bandwidth limits

Guests and visitors who aren't signed in are limited; signed-in users are
not. Requests straight from this machine (a loopback address, with no
`X-Forwarded-For`, `Forwarded` or `X-Real-IP` header) skip the limits too,
unless `RATE_LIMIT_LOCAL=limit`. A request through a proxy is never local,
even one running on this machine.

A client is its IP address, or its /64 for IPv6. Behind a reverse proxy such as
Caddy, list the proxy in `TRUSTED_PROXIES`: `X-Forwarded-For` is believed only
from those peers, read from the right, and the first address that isn't one of
them is the client. Client addresses stay in memory, are forgotten once a
client is idle, and are never logged.

Over a request limit, the answer is `429 Too Many Requests` with
`Retry-After`. Each file stream (`/file`, `/download`) of a limited client is
sent at full speed for its first `GUEST_STREAM_BURST` of playback, so starting
and seeking stay quick, then at `GUEST_STREAM_FACTOR` times the file's average
bit rate. A client opening more than `GUEST_STREAMS` streams ends its oldest
one (a player that seeks opens a new request before dropping the old one).

| Variable | Default | Meaning |
|----------|---------|---------|
| `TRUSTED_PROXIES` | (none) | Comma-separated IPs or CIDRs (`127.0.0.1, 10.0.0.0/8, ::1`) whose `X-Forwarded-For` is believed |
| `RATE_LIMIT_LOCAL` | `exempt` | `exempt` or `limit`: whether local, unforwarded requests are limited |
| `GUEST_RPS` | `10` | Requests a second per client, sustained |
| `GUEST_BURST` | `240` | Requests a client may make at once: about two browse pages of 60 cards with their thumbnails and hover previews |
| `GLOBAL_RPS` | `50` | Requests a second across every limited client |
| `GLOBAL_BURST` | `1000` | Burst across every limited client |
| `GUEST_STREAM_FACTOR` | `2.0` | A stream's pace as a multiple of its file's average bit rate |
| `GUEST_STREAM_BURST` | `20s` | Playback sent at full speed before pacing starts |
| `GUEST_FALLBACK_RATE` | `20Mbit` | Bit rate assumed for photos and for videos the metadata pass hasn't read yet |
| `GUEST_STREAMS` | `2` | Concurrent file streams per client |
| `GUEST_BANDWIDTH_CEILING` | `20MiB` | Total for all limited clients' file streams together. The server can't measure its uplink, so set this to what yours can spare |

Durations take a unit: `ms`, `s`, `m`, `h` or `d`. Rates take one too: bits
(`bit`, `kbit`, `Mbit`, `Gbit`) or bytes (`B`, `kB`, `MB`, `GB`, `KiB`, `MiB`,
`GiB`), optionally followed by `/s`. A value that can't be read stops the
server at startup, naming the variable.

## More like this

Every photo and video page shows up to 24 **More like this** cards beside the
player: videos for a video, photos for a photo, only from sections the viewer
may see, never the file itself or another copy of it (same content ID). Files
are compared by one score blended from every similarity family both have:
metadata (tags, performers, every level of the studio and collection chains,
and the words of titles and descriptions, weighted by how rare they are,
TF-IDF), and the visual, container and audio signatures that the Similarity
features background task extracts with `crates/mediasig`. A family a file
lacks (photos have no audio; a file the task hasn't reached yet has no
signature) is left out and the others fill its share. When fewer than 24
files match, the rest are the files after this one in its own folder.

| Variable | Default | Meaning |
|----------|---------|---------|
| `REC_FAMILY_WEIGHTS` | `0.6,0.25,0.15` | Metadata, visual, audio. The visual share is split 4:1 between what the frames look like and the container (geometry, duration, motion) |
| `REC_FIELD_WEIGHTS` | `1,1,0.7,0.7,0.5,0.3` | Tags, performers, studios, collections, title words, description words |
| `REC_DEBUG` | `off` | `on` shows admins, under every More like this and For you card, its score, its similarity in each family (`–` where a side lacks it), any push-down, and the metadata feature it shares most (or, sharing none, the family that adds most). For tuning the weights; nobody else ever sees it |

Weights are finite numbers of at least 0, not all 0; only ratios matter. A
value that can't be read stops the server at startup, naming the variable.

## For you

The home page is **For you**: a Videos section and a Photos section of 24
cards each, with a link to the rest of each list on its own page. Videos are
ranked only from your video signals and photos only from your photo signals.

Your taste is the files you liked (+1), disliked (−1.5) and logged (+3 per
entry), each fading to half after 120 days. Every file you may see is scored
against it with the same blend as More like this. Then files you disliked are
dropped, files you liked or logged in the last 14 days are pushed down (×0.5),
every fifth card is a recent addition you haven't voted on or logged that
scores above the median (picked fresh each day), and no page of 24 holds more
than 3 cards of one performer or one top-level studio. Guests, and anyone with
no likes, dislikes or log entries of a kind yet, see the newest additions.
Nothing here is collaborative: one user's signals never reach another's page.

Your list is kept for 10 minutes, or until you vote or log something or the
library changes. A page that scrolls past a rebuilt list offers to start over
instead of repeating or skipping cards.

| Variable | Default | Meaning |
|----------|---------|---------|
| `REC_W_LOG` | `3` | Weight of each orgasm-log entry |
| `REC_W_LIKE` | `1` | Weight of a like |
| `REC_W_DISLIKE` | `-1.5` | Weight of a dislike |
| `REC_W_WATCHED` | `0.5` | Weight of a video watched to the end (watch history) |
| `REC_HALF_LIFE_DAYS` | `120` | Days after which a signal counts half (above 0) |
| `REC_RECENT_DAYS` | `14` | Files logged this recently are pushed down |
| `REC_RECENT_FACTOR` | `0.5` | What their score is multiplied by (0 to 1) |
| `REC_LIKED_FACTOR` | `0.5` | What a liked file's score is multiplied by (0 to 1) |
| `REC_WATCHED_FACTOR` | `0.5` | What a watched video's score is multiplied by (0 to 1) |
| `REC_EXPLORE` | `0.2` | Share of cards used for discovery (0 to 1) |
| `REC_MAX_PER_SOURCE` | `3` | Cards per performer or top-level studio on a page of 24 |

As with the weights above, a value that can't be read stops the server at
startup, naming the variable.

## Routes

| Path                       | What it does                                              |
|----------------------------|-----------------------------------------------------------|
| `/`                        | For you: 24 videos and 24 photos                          |
| `/for-you/videos`, `/for-you/photos` | One kind's whole For you list, infinite scroll (`?after=<list>.<offset>`, `partial=1` for the next cards) |
| `/<section>`, `/<section>/…` | A section's folders + content grid, sorted by name, date added, release date or size (`?sort=…&dir=asc\|desc&folders=first\|last\|mixed`, `?kind=video\|photo` filters), 60 cards at a time with infinite scroll. A `pro` section lists studios, then sub-studios; an `amateur` one lists people, then their collections |
| `/view/<path>`             | Player / image viewer, download button, prev/next         |
| `/file/<path>`             | Inline file (HTTP Range, so video seeks)                  |
| `/download/<path>`         | Same file with `Content-Disposition: attachment`          |
| `/thumb/<path>`            | 480px JPEG thumbnail, generated on first request and cached |
| `/login`, `/logout`        | Log in (the only page a stranger sees; everything else redirects here, `/api` answers 401) and out |
| `/setup/<token>`           | One-time link: choose a password (or create the first admin) |
| `/account`                 | Your preferences (watch history, resume), sessions and password |
| `/me/history`              | Your watch history, newest first (only you see it); turn it off or clear it from `/account` |
| `/admin/users`             | Accounts (admins only; 404 for everyone else)             |
| `/admin/sections`          | Who may see each section (admins only)                    |

## Background tasks

For admins, the header
has an icon top right that spins while background work runs and opens a list of
every task: the library scan (initial scan, updates after file changes, hourly
reconciliation), the file watcher, the thumbnail queue (active, queued, failed)
and the full library rescan, which has a Run button. Elsewhere the icon is not
rendered and these routes answer 404:

| Route                       | What it does                                          |
|-----------------------------|-------------------------------------------------------|
| `GET /api/status`           | JSON snapshot of every task                           |
| `GET /api/status/events`    | Server-sent events: the snapshot now and on every change |
| `POST /api/tasks/<id>/run`  | Starts a triggerable task; 202, or 409 if it is already running |

Tasks implement `tasks::BackgroundTask` (and `tasks::Triggerable` if a user may
start them) and are registered in `main.rs`; see `src/tasks/`.

## Metadata (info + editor)

Every item page shows file info (container, duration, bit rate, per-stream codec,
resolution, fps, channels, ...) and, when editing is enabled, an editor for
**title, performers, release date, tags, description, source URL** and, for videos,
a **cover**. Supported: MP4 and MKV videos, JPEG and PNG photos (WebP/AVIF photos are
declared but `unimplemented!()`).

Edits never modify the original. An edit stages a working copy as a hidden temp file
next to it, patches that copy, re-parses and verifies it, fsyncs it and atomically
renames it over the original; a crash at any point leaves the original untouched. There
are no locks: readers keep the old inode until they are done, and the client sends the
etag it last saw so an out-of-band or concurrent change is reported (409) instead of
overwritten. Frames are never re-encoded and no existing tag, stream, chapter or
attachment is dropped.

**Drive wear.** The working copy is a *reflink* where the filesystem has them (btrfs,
XFS with reflinks, bcachefs, ZFS with block cloning): an instant clone that shares all
blocks with the original, so only the blocks that really change are written. Elsewhere
it is a plain copy, after a free-space check (HTTP 507 when there is no room). Both
video backends then patch the copy in place, and keep a `free` (MP4) / `Void` (MKV)
element after the tags as padding: an edit that fits the padding moves nothing and
touches one or two 4 KiB blocks. The first edit of a file whose tags have to grow past
their old room writes the file out once (with 32 KiB / 16 KiB of padding added), and
the edits after that fit. On a filesystem without reflinks every edit still writes a
whole copy. Set `REFLINK=off` to skip the explicit clone (`std::fs::copy` may still
clone on its own).

Each format reads a field from a fixed, ordered list of keys (first non-empty wins) and
always writes to the first key of that list, so a value you save can never be hidden by
an older one, and older values in lower-priority keys are left alone. Clearing a field
removes the whole chain. Tables live in `src/meta/video/*.rs` and `src/meta/photo/*.rs`.

| field       | MP4                         | MKV (global tag, TargetTypeValue 50)           | JPEG / PNG (XMP)                 |
|-------------|-----------------------------|------------------------------------------------|----------------------------------|
| title       | `©nam`                      | `TITLE`, Segment title                         | `dc:title`                       |
| performers  | `©ART`, `aART`              | `ACTOR`, `ARTIST`, `LEAD_PERFORMER`            | `dc:creator`                     |
| date        | `©day`                      | `DATE_RELEASED`, `DATE_RECORDED`               | `dc:date`                        |
| tags        | `keyw`, `©gen`              | `KEYWORDS` (comma list), `GENRE`               | `dc:subject`                     |
| description | `desc`, `ldes`, `©cmt`      | `DESCRIPTION`, `SUMMARY`, `SYNOPSIS`, `COMMENT`| `dc:description`                 |
| source      | `----:com.pornvault:source`, `purl`, `©url` | `URL`                          | `dc:source`                      |

EXIF / PNG text values are read as fallbacks for photos but never written; a photo field that
only has a value there cannot be cleared (the editor reports this).

A video holds two pictures, each optional and edited on its own: the **cover**, a
still (PNG/JPEG uploads are converted to WebP), and the **animated preview**, an
animated WebP kept untouched (no size cap). MKV: attachments `cover.webp` and
`preview.webp`. MP4: the standard `covr` atom only allows JPEG/PNG/BMP, so they are
stored in private freeform atoms (`----:com.pornvault:cover` and
`----:com.pornvault:preview`); other players do not display them, existing `covr` art
is kept and shown if there is no WebP cover. Older versions stored an animated preview
as the cover; it is read as the preview, and moved to its own slot on the next edit.

JSON API: `GET|PUT /api/meta/<path>`, `POST /api/cover-stage`,
`GET /api/cover-stage/<token>`, `GET /cover/<path>`, `GET /cover-preview/<path>`. See
`src/meta/api.rs`. Every route sits in one access group (public, pages, media, API,
admin; see `src/http/access.rs`), and library paths in URLs go through one extractor
that answers 404 for a section the visitor may not see. Cross-site writes are refused
for every route by tower-http's `CsrfLayer` (Sec-Fetch-Site, else Origin against Host).

Metadata is read by a background pass and kept in `<CACHE_DIR>/meta.bin`, a snapshot,
plus `meta.log`, the records changed since (folded into a new snapshot once it outgrows
it), with a record per file (its `(mtime, size)`, date added, and the metadata or the read
error). Pages never read files for metadata: until the pass reaches a new or changed
file, its page says "metadata pending". Date added is the file's birth time (else its
mtime) when the library first sees it, and edits keep it.

Every file also gets a content ID: XXH3-128 of its media payload (MP4/MOV `mdat`,
MKV/WebM Cluster contents, JPEG scan data, PNG `IDAT`/`fdAT`; the whole file for
other formats), so tag edits, renames and moves keep it while a re-encode or remux
gets a new one. Per-user data is keyed by it. A background pass ("Content IDs" in the
status panel) hashes every file once and keeps the results in `<CACHE_DIR>/ids.bin`;
after that only new or changed files are read, and a moved file (same mtime and size)
keeps its ID without being read again.

For recommendations, a low-priority pass ("Similarity features") gives every file a
160-byte [`mediasig`](crates/mediasig) signature, keyed by content ID: its colours,
layout, edges and brightness from sampled keyframes (about one per 20 seconds, 32 to
128 per video), its geometry and packet statistics from `ffprobe`, and its sound from
the whole audio track, streamed from ffmpeg as it is decoded. Photos get one frame
and no audio. The content-ID pass hands each new ID to it. Results go to
`<CACHE_DIR>/features.log` as they are made, and are folded into
`<CACHE_DIR>/features.bin` once at the next start; a file that fails is retried after
a day, or at once when the task is started from the status panel.

Signed-in users can like or dislike a video or photo (totals for everyone, never who
voted) and see what they liked at `/liked`, videos and photos in separate sections.
"I came" adds the file and the time to a private log at `/me/log` that only its owner
can see, not other users and not admins; entries can be deleted one by one or all at once. Both are kept in
`<STATE_DIR>/users/<user id>/` and go with the account when it is removed.

## Notes

- UI: server-rendered HTML styled by Beer CSS (vendored, no build step, no
  CDN). Which Beer element to use for what: [docs/ui-conventions.md](docs/ui-conventions.md).
- Thumbnails: photos via the `image` crate (EXIF rotation honoured). Videos use,
  in order: the cover image embedded in the file (MP4/MOV cover art, MKV cover
  attachment; disable with `EMBEDDED_THUMBS=0`), else a frame from the middle of
  the video (duration from `ffprobe`), else the first frame. The grid shows that
  still at once and plays the animated preview (the stored one, else 12 short
  clips) over it on hover once it has arrived. The cache key includes mtime and
  size, so replacing a file refreshes its thumbnail.
- Sidecar images are not library items: they are left out of listings, search and
  every file route. A folder's `cover.jpg` / `.png` / `.webp` (any image type, any
  case; Jellyfin/Kodi style) is its card picture, before its first file; a folder
  with no files of its own still takes its first child's picture. An image with a
  video's file name, extension aside (`clip.jpg` beside `clip.mp4`, matched
  case-sensitively), is that video's still (see `SIDECAR_STILLS`): its grid and
  poster picture when the file has no still of its own (before a generated frame),
  and one click in the editor's cover section ("Use sidecar image") stages it to
  embed. Embedding it leaves the image file where it is. When several
  fit, jpg, jpeg, png, webp, avif, gif, bmp is the order of preference.
- Path handling: every segment is validated (no empty, dot-prefixed, `\` or NUL
  segments) and only files inside a section the visitor may
  see, with a known extension, are served. Symlinks inside the library are followed deliberately.
- The library is indexed in memory and watched for changes; new files appear
  within seconds (and at the latest at the hourly reconciliation).

## Not in the MVP

Age gate.
