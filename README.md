<p align="center">
  <img src="static/logo.svg" alt="" width="96" height="96">
</p>

# Lewdex

Lewdex is a self-hosted web app for a porn library you keep yourself, and for
sharing it with the people you choose. Point it at your folders and it gives
you a fast, private site to browse, search, watch and tag them, from a desktop
or a phone.

There are no uploads and no database: **your folder layout is the
catalogue**, and anything you edit is written into the files themselves.
Move the files, back them up or open them in another app, and nothing is lost.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/home-dark.webp">
  <img src="docs/screenshots/home-light.webp" alt="The For you home page: a grid of video cards">
</picture>

* [Features](#features)
* [Screenshots](#screenshots)
* [Quick start](#quick-start)
* [Organising your library](#organising-your-library)
* [Accounts and sharing](#accounts-and-sharing)
* [Recommendations](#recommendations)
* [Editing metadata](#editing-metadata)
* [Deleting files](#deleting-files)
* [Running behind a reverse proxy](#running-behind-a-reverse-proxy)
* [Configuration](#configuration)
* [What Lewdex keeps, and where](#what-lewdex-keeps-and-where)
* [Development](#development)

## Features

* **Browse** your folders as a grid of cards, sorted by name, date added,
  release date or size, with folders first, last or mixed in. Hover a video's
  card for an animated preview; on a phone, the card in the middle of the
  screen plays as you scroll. The grid scrolls endlessly, 60 cards at a time.
  Switch between a grid of even 16:9 cards and a masonry layout, where every
  card keeps its picture's shape; the choice is remembered on that device.
* **Watch** in the browser, with seeking, a download button and previous/next.
  Lewdex remembers where you stopped and starts there next time, with a
  "Start over" button.
* **Search** titles, performers, studios, collections, tags, descriptions and
  file names, with typo tolerance, `"quoted phrases"` and `-excluded` words.
  Narrow the results by kind, duration, resolution, date added, release
  date, tag, performer, studio or collection.
* **For you**: a home page ranked from what you liked, disliked, logged and
  watched to the end. **More like this**: beside every video and photo,
  others like it, judged by their metadata and by how they look and sound.
  Nothing is sent anywhere and nothing is collaborative: your taste only
  shapes your own pages.
* **Like or dislike** videos and photos, and keep a private log of what you
  came to (no other user sees it; see [what admins can see](#what-admins-can-see)).
* **Watch history** with resume spots and marks on the videos you've started
  or watched, private to you; turn it off or clear it from your account page.
* **Edit metadata** (title, performers, release date, tags, description,
  source URL, cover and animated preview) of MP4, MKV, JPEG and PNG files,
  written into the file in standard tags that other players read too.
* **Delete** files as an admin: they go to a trash bin, where they can be
  restored or deleted for good.
* **Share** with accounts (admins and users), time-limited **guest passes**
  for read-only browsing, and **signed links** to a single file or to your orgasm log. Each section
  of the library can be opened to guests, to users or to admins only.
* **Light and dark** themes, and a layout that works on a phone.
* **Private by design**: no email addresses or other personal data, no
  analytics, nothing loaded from another site, `noindex` on every page.

## Screenshots

The masonry layout, where every card keeps its picture's shape (the grid and
masonry buttons on any folder page switch it, and the choice is remembered on
that device):

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/masonry-dark.webp">
  <img src="docs/screenshots/masonry-light.webp" alt="Photos in the masonry layout: portraits and landscapes stacked in columns">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/masonry-phone-dark.webp">
  <img src="docs/screenshots/masonry-phone-light.webp" alt="The masonry layout on a phone: two columns of photos, and the home page">
</picture>

The video page, with its details and More like this:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/video-dark.webp">
  <img src="docs/screenshots/video-light.webp" alt="A video page with the player, like and log buttons, details and More like this">
</picture>

A photo:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/photo-dark.webp">
  <img src="docs/screenshots/photo-light.webp" alt="A photo page with More like this">
</picture>

Search, with typo tolerance and highlighted matches:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/search-dark.webp">
  <img src="docs/screenshots/search-light.webp" alt="Search results for "spacewalk"">
</picture>

On a phone:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/phone-dark.webp">
  <img src="docs/screenshots/phone-light.webp" alt="The home page, a video, a section and search on a phone">
</picture>

The demo library is public domain media from NASA; see
[docs/screenshots](docs/screenshots/README.md) for the sources.

## Quick start

### Docker Compose

Each release publishes an image to `ghcr.io/ladysharkyshark/lewdex`. It runs
as uid/gid `1000:1000` on port 3000 and reads three folders: the library at
`/media`, the cache at `/cache` and the state at `/state`. It needs to write
all three (metadata edits write into your media files), so make them first,
owned by the user it runs as, and set `user:` if that isn't 1000.

[`compose.example.yaml`](compose.example.yaml) runs Lewdex behind
[Caddy](https://caddyserver.com), which gets a certificate for you:

```sh
cp compose.example.yaml compose.yaml   # then change the lines marked CHANGE
docker login ghcr.io                   # once: a token with read:packages
docker compose run --rm -it lewdex create-admin <username>
docker compose up -d
```

If you already run a reverse proxy, see
[Running behind a reverse proxy](#running-behind-a-reverse-proxy).

The image tags are `X.Y.Z` for every release and `latest` for the newest
release that isn't a pre-release.

Every release image is signed with [cosign](https://github.com/sigstore/cosign)
(keyless, by the release workflow) and has a build provenance attestation.
To check one before you run it, and to pin it so a moved tag can't swap it:

```sh
cosign verify ghcr.io/ladysharkyshark/lewdex:X.Y.Z \
  --certificate-identity-regexp '^https://github.com/ladysharkyshark/lewdex/\.github/workflows/release\.yml@refs/tags/v' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
gh attestation verify oci://ghcr.io/ladysharkyshark/lewdex:X.Y.Z --repo ladysharkyshark/lewdex
```

Both print the image digest; use it in `compose.yaml` as
`image: ghcr.io/ladysharkyshark/lewdex:X.Y.Z@sha256:<digest>`.

### Nix

From a checkout:

```sh
nix run
```

The flake pins the Rust toolchain and an ffmpeg, and also builds the
container image (`nix build .#image`, then `docker load < result`).

### From source

You need a current stable Rust, and `ffmpeg` and `ffprobe` on your `PATH`
(8.1 or newer for rotated and tiled AVIF photos).

```sh
cargo run --release
# → http://127.0.0.1:3000
```

### The first admin

On a first start with no accounts, Lewdex logs a one-time link,
`/setup/<token>`. Open it from the same machine (it only works from loopback,
not through a proxy) and choose a username and password.

Where you can't do that (in a container, or on a remote server), stop the
server and run `lewdex create-admin <username>` instead. It asks for the
password twice; `--password-stdin` reads it from one line of standard input.

Then add a section (below) and open it up at `/admin/sections`: a new section
is visible to admins only until you do.

## Organising your library

The library lives in `MEDIA_ROOT`. Each top-level folder that holds a
`section.toml` is a **section**, with its own entry in the menu bar:

```
media/
  films/section.toml                         type = "pro"
  films/<Studio>/<Sub-studio>/.../<file>     studios nest to any depth
  people/section.toml                        type = "amateur"
  people/<Person>/<Collection>/.../<file>    one folder per person
```

```toml
# MEDIA_ROOT/films/section.toml
type = "pro"     # how the folders inside are read: "pro" or "amateur"
name = "Films"   # shown in the menu bar, the crumbs and the section's title
icon = "movie"   # the menu bar icon: a Material Symbols name
```

All three keys are required, and any other key is an error, so a typo isn't
silently ignored.

* `type = "pro"`: `<Studio>/<Sub-studio>/…/<file>`. Each folder is a studio
  inside the one above, and a file's studios are shown under it and searchable.
* `type = "amateur"`: `<Person>/<Collection>/…/<file>`. The first folder is a
  person, counted as a performer of everything in it; the folders below it
  are collections.

The folder's name is the section's URL (`/films/…`) and how Lewdex remembers
who may see it, so renaming the folder makes it a new section. The `name` is
only for display and can change freely. `icon` is any name from
[`src/sections/material-symbols.txt`](src/sections/material-symbols.txt).

Sections are read at startup, so adding one or changing a `section.toml`
takes a restart. A section whose `section.toml` is missing, can't be read or
has a mistake in it is logged as an error and left out entirely, even for
admins. Files straight in `MEDIA_ROOT` are ignored.

**Files.** Photos (`jpg jpeg png webp gif avif bmp`) and videos
(`mp4 m4v webm mkv mov avi wmv mpg mpeg`) are picked up automatically. Other
files, and anything whose name starts with `.`, are ignored and never served.
Folders with no media are hidden. New, moved and deleted files show up within
seconds; on network filesystems that don't report changes, at the latest at
the hourly check.

**Covers and stills.** A folder's `cover.jpg` (or `.png`, `.webp`, any image
type, any case, as Jellyfin and Kodi use) is that folder's card picture. An
image named like a video (`clip.jpg` beside `clip.mp4`) is that video's still
(see `SIDECAR_STILLS`), and the editor can embed it in the video with one
click. Neither is listed as a photo of its own.

**Thumbnails** are made the first time they are needed and kept in the cache.
A video's still is, in order: a cover set in the editor, cover art already
embedded in the file, a frame from the middle, or the first frame. Its
animated preview is one stored in the file, or else 12 short clips from
across the video. "Generate all thumbnails" in the status panel makes every
thumbnail ahead of time.

## Accounts and sharing

Everything but the login page needs a login, and there is no sign-up: an
admin makes every account.

* **Admins** browse, edit metadata, run background tasks, and manage
  accounts, guest passes and sections.
* **Users** browse, watch, download, search, like and log, and can make share
  links.
* **Guests**, with a guest pass, browse, watch, search and read metadata, but
  can't download, edit, rate or log.

**More accounts** (`/admin/users`): pick a username and a role and Lewdex
gives you a one-time setup link to send to the person, who chooses their own
password. "New setup link" does the same for a forgotten password. The last
admin can't be removed or demoted.

### What admins can see

Likes, the log and watch history are private from other users, not from the
server's admins. An admin can give any account a new setup link, use it, and
log in as that person, and anyone with access to the server can read
`STATE_DIR`, where these files are stored unencrypted (readable only by
Lewdex's own user). Give the admin role only to people you'd trust with that.

**Guest passes** (`/admin/passes`): give a pass a label and a lifetime and
you get a link, shown only once. Anyone who opens it can browse until the
pass expires, and revoking it ends it at once for everyone who used it.
Lewdex keeps nothing about who used a pass.

**Share links**: on a file's page, "Share link" makes a signed link to that
one file that works without a login until `MEDIA_LINK_TTL` runs out. It stops
early if its user presses "Revoke my shared links" on the account page, logs
out everywhere, changes their password, is removed, or can no longer see the
file. "Share my log" on your log page does the same for your orgasm log:
whoever opens the link sees the time of each entry and the title of each
file, but can't open or play the files.

**Sections** are each visible to `guests` (guests and accounts), `users`
(accounts only) or `admins`, set at `/admin/sections`. Anything in a section
someone may not see answers "not found" and is left out of every listing,
search result and count.

**Your account** (`/account`) lists every device you're logged in on, with a
log-out button for each and "Log out everywhere", and has your preferences
and a password change.

**App tokens**, on your account page, let another app use Lewdex as you:
make one per app and paste it in. It can see and do everything you can,
except manage accounts and guest passes. Revoke it on the same page; logging
out everywhere or changing your password ends them all. To write an app, see
the [JSON API](docs/api.md).

Passwords are hashed with Argon2id. Failed logins are slowed down per account
and per address (after three, a delay that starts at 1 second and doubles up
to 15 minutes, but never a lockout), and an unknown username looks exactly
like a wrong password.

## Recommendations

**More like this**, on every video and photo page, shows up to 24 files like
it from the sections you may see. Files are compared on their metadata (tags,
performers, studios, collections, and the words of titles and descriptions,
with rarer ones counting more) and on signatures of how they look and sound,
which the "Similarity features" background task computes once per file.
No machine learning is involved. When fewer than 24 files match, the rest are
the files after this one in its folder.

**For you**, the home page, ranks every video and every photo against your
own signals: what you liked, disliked, logged and watched to the end, with
older signals fading. Files you disliked are left out, recent favourites are
pushed down so the page doesn't repeat itself, every fifth card is something
new you haven't seen, and no performer or studio takes over a page. Guests,
and anyone without signals yet, see the newest additions.

The weights behind both can be tuned (see
[Configuration](#recommendations-1)); `REC_DEBUG=on` shows admins each
card's scores while you do.

## Editing metadata

When editing is on (`EDITING`, on by default), admins can edit a file's
title, performers, release date, tags, description and source URL from its
page, and for videos the cover and the animated preview. This works for MP4,
MKV, JPEG and PNG files. Every page also shows the file's technical details:
container, duration, bit rate, and each stream's codec, resolution, frame rate
and channels.

Edits are written into the file, in the tags that other software reads:

| Field       | MP4                                    | MKV (global tag, TargetTypeValue 50)           | JPEG / PNG (XMP)  |
|-------------|----------------------------------------|------------------------------------------------|-------------------|
| title       | `©nam`                                 | `TITLE`, Segment title                         | `dc:title`        |
| performers  | `©ART`, `aART`                         | `ACTOR`, `ARTIST`, `LEAD_PERFORMER`            | `dc:creator`      |
| date        | `©day`                                 | `DATE_RELEASED`, `DATE_RECORDED`               | `dc:date`         |
| tags        | `keyw`, `©gen`                         | `KEYWORDS` (comma list), `GENRE`               | `dc:subject`      |
| description | `desc`, `ldes`, `©cmt`                 | `DESCRIPTION`, `SUMMARY`, `SYNOPSIS`, `COMMENT`| `dc:description`  |
| source      | `----:com.lewdex:source`, `purl`, `©url` | `URL`                                        | `dc:source`       |

Each field is read from the first of its tags that has a value, and always
written to the first, so what you save is what you see. Photos also fall back
to EXIF and PNG text for reading, but those are never written.

Covers are stored as WebP. In MKV files they are the attachments `cover.webp`
and `preview.webp`; in MP4 files, whose standard cover tag can't hold WebP,
they are the private tags `----:com.lewdex:cover` and `----:com.lewdex:preview`,
and any existing cover art is kept.

**Your files are safe.** An edit is made on a copy next to the original,
checked, and only then swapped in, so a crash or a full disk leaves the
original untouched; nothing is re-encoded and no stream, chapter or other tag
is dropped. If someone else changed the file in the meantime, Lewdex tells you
instead of overwriting their change. On filesystems with reflinks (btrfs, XFS,
bcachefs, ZFS with block cloning) the copy is free and an edit writes only a
few kilobytes; elsewhere every edit writes a full copy, after checking there is
room for it.

## Deleting files

While editing is on, admins have a delete button on every file's page. A
deleted file isn't removed: it moves to the trash, along with a video's
same-name still. The trash page (account menu, "Trash") lists what's there,
with when each file was deleted, and can put a file back where it was or
delete it for good, one at a time or all at once. Lewdex asks before anything
is deleted for good. A file is never restored over another one that has since
taken its place.

Deleting a file for good also deletes every user's like or dislike of it and
its watch history entries, unless a copy of it is still in the library or the
trash. Orgasm log entries are kept; the log says the file was deleted. While a
file is in the trash, all of these are kept and the lists say it was deleted;
restoring it brings it back as it was.

The trash is the folder `.trash` inside `MEDIA_ROOT` unless `TRASH_DIR` says
otherwise. Moving a file there is a rename, so `TRASH_DIR` must be on the same
mount as `MEDIA_ROOT`: Lewdex checks at startup by moving a test file, and
refuses to start if it can't. In Docker, two volumes count as different mounts
even when they are folders of one disk, so a `TRASH_DIR` outside `MEDIA_ROOT`
must be inside the same volume (mount a folder that holds both). Inside
`MEDIA_ROOT`, its name (or a folder above it) must start with `.`, so the
library doesn't list it.

## Running behind a reverse proxy

Lewdex listens on `127.0.0.1:3000` by default (`BIND`). To reach it from other
machines, put it behind a reverse proxy that handles TLS, and tell Lewdex two
things about it:

* `ALLOWED_HOSTS`: the host names it is served under. Requests for any other
  name (besides IP addresses and `localhost`) are refused, which stops DNS
  rebinding attacks.
* `TRUSTED_PROXIES`: the proxy's address. Lewdex only believes
  `X-Forwarded-For` from these addresses, and uses it for rate limits and
  login throttling.

[`compose.example.yaml`](compose.example.yaml) puts Lewdex and Caddy in one
Compose project, on their own network, with Caddy at a fixed address.

**With a proxy you already run** in its own Compose project, publish Lewdex's
port on the Docker bridge only, so it isn't reachable from outside the host,
and have the proxy reach it through the host:

```yaml
# Lewdex's compose.yaml
services:
  lewdex:
    image: ghcr.io/ladysharkyshark/lewdex:latest
    ports:
      - "172.17.0.1:3000:3000"
    environment:
      ALLOWED_HOSTS: lewdex.example.org
      TRUSTED_PROXIES: 172.16.0.0/12   # Docker's own networks
```

```yaml
# the proxy's compose.yaml
services:
  caddy:
    extra_hosts:
      - "host.docker.internal:host-gateway"
```

```
# Caddyfile
lewdex.example.org {
  reverse_proxy host.docker.internal:3000
}
```

Behind a proxy the `/setup` link doesn't work, so make the first admin with
`docker compose run --rm -it lewdex create-admin <username>`.

## Configuration

Lewdex is configured with environment variables. `lewdex settings` prints this
list with the defaults, and `lewdex --help` lists the commands. A value that is
set but can't be used, such as `REFLINK=maybe` or a duration without a unit
(`SESSION_TTL=30`), stops the server at startup with an error naming the
variable.

Switches take `on`/`off`, `1`/`0`, `true`/`false` or `yes`/`no`. Durations
take a unit: `500ms`, `90s`, `15m`, `48h`, `30d`, `1h 30m`. Rates take bits
(`bit`, `kbit`, `Mbit`, `Gbit`) or bytes (`B`, `kB`, `MB`, `GB`, `KiB`, `MiB`,
`GiB`), optionally followed by `/s`.

### Folders and server

| Variable     | Default          | Meaning                                  |
|--------------|------------------|------------------------------------------|
| `MEDIA_ROOT` | `./media`        | Library root, created if missing. Only its folders with a `section.toml` are served (see [Organising your library](#organising-your-library)) |
| `CACHE_DIR`  | `./cache`        | Thumbnails, metadata, content IDs and similarity signatures, all rebuilt from the media if lost. Pruned hourly to what the library still holds |
| `STATE_DIR`  | `./state`        | What can't be rebuilt from the media (accounts, guest passes, section visibility, likes, logs, watch history). Created with mode `0700`, files `0600`, written atomically; locked while the server runs. Must not be inside `CACHE_DIR` or `MEDIA_ROOT` (or contain them): the server refuses to start. Back it up |
| `BIND`       | `127.0.0.1:3000` | Listen address                           |
| `ALLOWED_HOSTS` | (none)        | Comma-separated host names the server answers to, besides IP addresses and `localhost` (e.g. `vault.home.arpa`) |
| `FFMPEG` / `FFPROBE` | `ffmpeg` / `ffprobe` | The programs to run, looked up on `PATH` unless a path is given |

### Thumbnails and background work

| Variable     | Default          | Meaning                                  |
|--------------|------------------|------------------------------------------|
| `THUMB_SIZE` | `480`             | Still thumbnails, in pixels: photos and covers fit within a square this size (never upscaled), frames from videos are this wide. 16 to 4096 |
| `PREVIEW_SIZE` | `480`           | Width of animated video previews in pixels (even, 16 to 4096). Frames keep the video's aspect ratio; nothing is cropped (the page crops to the card). A preview embedded in a file is served as it is |
| `THUMB_JOBS` | number of CPUs  | Still thumbnails ffmpeg makes at once |
| `PREVIEW_JOBS` | half the CPUs  | Animated previews ffmpeg makes at once (at least 1) |
| `GUEST_THUMB_JOBS` | `1`         | Thumbnails and previews made at once for guests and signed-link holders. They only ever use these slots, never the `THUMB_JOBS`/`PREVIEW_JOBS` ones, so they can't hold up signed-in users |
| `SIMFEAT_JOBS` | `1`             | How many files the "Similarity features" pass decodes at once. It shares the still-thumbnail ffmpeg slots at background priority, so thumbnails someone is looking at always go first |
| `EMBEDDED_THUMBS` | `1`         | Use cover art embedded in videos as the thumbnail; `0`/`false`/`no`/`off` always generates a frame |
| `SIDECAR_STILLS` | `1`          | Treat an image with a video's file name (`clip.jpg` beside `clip.mp4`) as that video's still, hidden from the library; `0`/`false`/`no`/`off` lists it as a photo |

Changing `THUMB_SIZE` or `PREVIEW_SIZE` makes new thumbnails as they are next
viewed (or all at once with "Generate all thumbnails"); the old ones are shown
until then.

### Editing

| Variable     | Default          | Meaning                                  |
|--------------|------------------|------------------------------------------|
| `EDITING`    | `on`             | `off` turns metadata editing off for everyone; when on, only admins edit |
| `REFLINK`    | `1`              | Try a reflink (instant copy-on-write clone) when staging an edit; `0`/`false`/`no`/`off` always copies |
| `TRASH_DIR`  | `MEDIA_ROOT/.trash` | Where deleted files go (see [Deleting files](#deleting-files)). Must be on the same mount as `MEDIA_ROOT`, and hidden (a name starting with `.`) if inside it. Not used while `EDITING` is off |

### Accounts and sharing

| Variable     | Default          | Meaning                                  |
|--------------|------------------|------------------------------------------|
| `SESSION_TTL` | `30d`           | A login ends after this long without a request (`90m`, `48h`, `30d`; a bare number is refused) |
| `ABSOLUTE_SESSION_TTL` | `90d`  | A login ends this long after it began, however much it is used |
| `SETUP_LINK_TTL` | `48h`        | How long a one-time setup link (new account or password reset) works |
| `PASSWORD_LOGIN` | `all`        | Who may log in with a password: `all`, `admins` or `off` |
| `LOGIN_FAILURES_PER_HOUR` | `100` | Wrong passwords for one account, from anywhere, before only browsers that logged into it before may try again that hour |
| `GUEST_PASS_DEFAULT` | `14d`    | Lifetime pre-filled when an admin makes a guest pass |
| `GUEST_PASS_MIN` / `GUEST_PASS_MAX` | `1h` / `90d` | Bounds on a guest pass's lifetime; anything outside is brought within |
| `MEDIA_LINK_TTL` | `24h`        | How long a signed link ("Share link" and "Share my log") works |
| `NEW_SECTION_VISIBILITY` | `admins` | Who may see a section the first time the server sees it: `guests`, `users` or `admins` |

### Likes and watch history

| Variable     | Default          | Meaning                                  |
|--------------|------------------|------------------------------------------|
| `RATING_MIN_VOTES` | `3` | Votes a video needs before its like and dislike totals are shown (admins always see them). Keeps one person's vote from showing when only a few people use the server. `0` shows totals always |
| `RESUME_MIN_PCT` | `5` | Watch history: a video stopped before this percentage isn't recorded and gets no resume spot (Jellyfin's default) |
| `RESUME_MAX_PCT` | `90` | Watch history: a video stopped at or past this percentage is marked watched and its resume spot cleared |
| `RESUME_MIN_SECS` | `300` | Watch history: videos shorter than this many seconds never get a resume spot |

### Request and bandwidth limits

Guests and visitors who aren't logged in are limited; logged-in users are
not, and neither are requests straight from this machine (loopback, with no
forwarding header) unless `RATE_LIMIT_LOCAL=limit`. A client is one IP
address, or one /64 for IPv6. Over a limit, the answer is
`429 Too Many Requests` with `Retry-After`.

Each video or download a limited client streams is sent at full speed for its
first `GUEST_STREAM_BURST` of playback, so starting and seeking stay quick,
and then at `GUEST_STREAM_FACTOR` times the file's bit rate. A client that
opens more than `GUEST_STREAMS` streams loses its oldest one.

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

### Recommendations

Weights are numbers of at least 0, not all 0; only their ratios matter.

| Variable | Default | Meaning |
|----------|---------|---------|
| `REC_FAMILY_WEIGHTS` | `0.6,0.25,0.15` | Metadata, visual, audio. The visual share is split 4:1 between what the frames look like and the container (geometry, duration, motion) |
| `REC_FIELD_WEIGHTS` | `1,1,0.7,0.7,0.5,0.3` | Tags, performers, studios, collections, title words, description words |
| `REC_DEBUG` | `off` | `on` shows admins, under every More like this and For you card, its score, its similarity in each family (`–` where a side lacks it), any push-down, and the metadata feature it shares most (or, sharing none, the family that adds most). For tuning the weights; nobody else ever sees it |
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

### Logging

Logs go to standard error, filtered by `RUST_LOG` (default
`lewdex=info,vaultauth=info,statedir=info`). Use `lewdex=debug` for detailed
diagnostics, `lewdex=trace` to see cache hits too, or `lewdex=warn` for
warnings and errors only. Debug logs can include file paths, so keep them
private. Lewdex never logs who liked or logged what, and never logs client
addresses.

## What Lewdex keeps, and where

**Your media files** are only ever changed by a metadata edit you make, or
moved to the trash (and from there deleted for good) by an admin.

**`CACHE_DIR`** holds what Lewdex works out from your files: thumbnails,
metadata, content IDs and similarity signatures. You can delete it at any time
(with the server stopped); it is rebuilt in the background.

**`STATE_DIR`** holds everything else, and is the folder to back up:

* accounts: a random ID, the username, the role and the password hash. No
  email address or anything else about the person;
* sessions: a hash of each session cookie, a rough device label ("Firefox on
  Linux"), and when it started and was last used;
* guest passes and setup links, stored only as hashes;
* which section each group may see;
* each user's likes, log, watch history and preferences, in a folder of
  their own that is deleted with the account.

Likes, logs and watch history are tied to a file's content, not its name, so
they follow a file when you rename or move it or edit its tags.

Every response tells search engines not to index it, and pages can't be
framed by other sites. Nothing is loaded from a CDN or any other site.

## Development

Developer documentation (architecture, storage formats, the HTTP layers,
background work, testing and releases) is in [`docs/`](docs/README.md).

Lewdex is written in Rust, with axum and maud, and styled with a vendored
[Beer CSS](https://www.beercss.com). There is no frontend build step.

## Licence

Lewdex is released into the public domain under the [Unlicense](UNLICENSE).
