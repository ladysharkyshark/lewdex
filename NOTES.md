# PornVault — project notes (handoff for a new chat)

Last updated: 2026-12-17.

## 1. What this is

A self-hosted Rust web app that serves an adult media library the owner manages
by hand. Photos and videos only. No uploads by visitors, no database: **the
folder layout is the source of truth**. A process-lifetime, in-memory index
serves listings, counts and covers; filesystem notifications and hourly
reconciliation pick up changes. No database or on-disk index is used.

Requirements from the owner:
- **Pro section**: browse by studio, with sub-categories / sub-studios (nested folders, indexed up to depth 16).
- **Amateur section**: content grouped by the person featured.
- Thumbnail previews for all content.
- **Most important: direct download links** to the files.
- Good web UI with distinct sections.
- MVP scope: photos and videos attributed to individuals/studios.

Status: MVP complete, indexing and thumbnail tests present. No auth.

## 2. How to work with me (collaboration rules)

- Owner programs in Rust, is experienced. Arch Linux, **helix** editor (not VS Code).
- **Latest versions of everything.** Add deps with `cargo add`; don't pin old versions from memory.
- **Read the real docs/source before asserting any API shape**, and confirm your own prior assumptions yourself. Crate sources are in `~/.cargo/registry/src/*/`, docs via `cargo doc --open`. Do not guess from training data; several APIs below differ from what older docs say.
- Prefer FOSS and zero-cost tools. Don't suggest paid or proprietary software when a free/open alternative exists.
- Workflow is **patch-based, no repo access for the assistant**: the owner pastes/uploads the relevant files or `git diff`; the assistant replies with a `git apply`-able patch or full changed files. The assistant never needs SSH keys, tokens or `.env` contents. Do not ask for them.
- Keep replies compact: diffs over whole files, specific over exhaustive.
- Test changes (build + run against generated sample media) before declaring them done, when a shell is available.

## 3. Stack and versions (as of 2026-12-14)

Toolchain: rustc/cargo 1.97.0, edition 2024 (code uses let-chains: `if let … && let …`).

| Crate | Version | Used for |
|---|---|---|
| axum | 0.8.9 | HTTP routing/server |
| tokio | 1.54.2 (full) | runtime, process, sync |
| tower | 0.5.3 | `ServiceExt::oneshot` |
| tower-http | 0.7.1 (`fs`) | `ServeFile` (Range, conditional requests) |
| maud | 0.28.0 (`axum`) | HTML templates |
| image | 0.25.10 | photo thumbnails |
| notify | 8.2 | recursive filesystem notifications and change events |
| percent-encoding | 2.3.2 | URL path escaping |
| tracing / tracing-subscriber | 0.1.44 / 0.3.23 | logging |

System dependencies: `ffmpeg` and `ffprobe` on PATH (video and AVIF thumbnails; 8.1+ for AVIF rotation and tile grids). Re-run `cargo add`/`cargo update` to check for newer versions before assuming these are current.

Dev shells (`flake.nix`, entered by direnv via `.envrc`): `nix develop` gives latest stable Rust (rust-overlay, with rust-src, rust-analyzer, llvm-tools), ffmpeg/ffprobe, mediainfo, cargo-llvm-cov, cargo-insta, cargo-audit, bacon, tokei, ripgrep, eza and repomix, and sets `PORNVAULT_REQUIRE_FFMPEG=1`. CI runs its jobs inside this shell (`nix develop --command …`), so CI and local builds share one toolchain and ffmpeg pinned by `flake.lock`. `nix develop .#nightly` is the same on the latest nightly plus cargo-fuzz, for fuzzing and `cargo llvm-cov --branch`. Add any new dev tool to the flake.

### API facts verified from crate source (don't re-assume)

- **maud 0.28**: the type is `maud::Html`. `Markup` is a *deprecated alias*; `PreEscaped` no longer exists. Raw HTML only via `Html::from_already_escaped(..)` / `from_already_escaped_const(..)` (avoided here; CSS is served as a separate file). `Html` implements axum `IntoResponse` (content-type `text/html; charset=utf-8`) under the `axum` feature. `(DOCTYPE)` is an `Html` const. Syntax used: `@if`, `@for`, `@let`, `@match`, class toggle `a.chip.active[cond]`.
- **axum 0.8**: path params are `/{name}`; wildcard is `/{*path}` and **does not match an empty remainder**, so `/pro` and `/pro/{*path}` are separate routes. `axum::serve(listener, router)` takes the `Router` directly. `Request` extractor must be the last argument.
- **tower-http 0.7.1**: `ServeFile::new(path)` ignores the request URI and serves that one file; implements `Service<Request<B>>` with `Error = Infallible`. Use with `tower::ServiceExt::oneshot`, then `resp.map(axum::body::Body::new)`.
- **image 0.25.10**: EXIF-aware thumbnailing = `ImageReader::open(p)?.with_guessed_format()?.into_decoder()?`, `decoder.orientation()?` (needs `use image::ImageDecoder`), `DynamicImage::from_decoder(decoder)?`, `img.apply_orientation(o)`, `img.thumbnail(w, h)`, `.into_rgb8()`, `DynamicImage::ImageRgb8(..).save_with_format(path, ImageFormat::Jpeg)`.
- **percent-encoding 2.3.2**: `NON_ALPHANUMERIC` is `&AsciiSet`; `AsciiSet::remove` is `const fn`, so `const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-')…;` works.

## 4. Layout on disk

```
media/                         MEDIA_ROOT (default ./media)
  pro/<Studio>/<Sub-studio>/…/<file>
  amateur/<Person>/<file>      (nested "collections" under a person also work)
cache/thumbs/<hash>.jpg        CACHE_DIR (default ./cache)
cache/thumbs/<hash>.webp       video grid thumbnails: animated WebP, frame 0 = still (/preview)
```

- Photos: `jpg jpeg png webp gif avif bmp`. Videos: `mp4 m4v webm mkv mov avi wmv mpg mpeg`.
- Ignored/never served: other file types, anything starting with `.`, folders with zero media (hidden from listings).
- Env vars: `MEDIA_ROOT`, `CACHE_DIR`, `BIND` (default `127.0.0.1:3000`), `EMBEDDED_THUMBS` (default on; `0`/`false`/`no`/`off` disables embedded video covers).

## 5. Code map

```
Cargo.toml
README.md                 user-facing overview
NOTES.md                  this file
static/style.css          dark theme; served at /static/style.css (include_str!)
src/main.rs               state, routes, handlers, file serving, Content-Disposition
src/library.rs            path validation, media-file resolution, indexed listing API
src/index.rs              in-memory catalogue, scanning, watcher, refresh, reconciliation
src/index/tests.rs        deterministic filesystem-free indexing tests
src/thumbs.rs             lazy thumbnail cache (image crate / ffmpeg)
src/views.rs              maud templates + URL/size helpers
```

### main.rs
- `AppState { lib, thumbs, meta, policy }`.
- Whole router is wrapped in `security::host_guard` (421 unless Host is an IP literal, `localhost`/`*.localhost`, or in `ALLOWED_HOSTS`: DNS-rebinding defence) and `security::response_headers` (`nosniff`, `frame-ancestors 'none'`).
- `prune_caches` runs `janitor::run` at startup and hourly (see janitor.rs below).
- Routes: `/`, `/static/style.css`, `/pro`, `/pro/{*path}`, `/amateur`, `/amateur/{*path}`, `/view/{*path}`, `/file/{*path}`, `/download/{*path}`, `/thumb/{*path}`, `/preview/{*path}` (video grid thumbnail, animated WebP), `/static/preview.js`, `/static/scroll.js`; fallback = 404 page. `router(state)` builds the whole app, so `src/route_tests.rs` drives it with `oneshot` against a temporary library.
- Handlers use `blocking()` (`spawn_blocking`) for synchronous file validation/metadata;
  catalogue reads are in-memory, while directory scans run on the dedicated index worker.
- `browse()` shared by the four section routes. Query (parsed manually from `RawQuery`; unknown values fall back to defaults): `sort=name|added|released|size`, `dir=asc|desc` (default asc for name, desc otherwise), `folders=first|last|mixed`, `kind=video|photo`, `after=<cursor>` (base64url, bound to its order; malformed or foreign → 400), `partial=1` (only the cards plus the next `a.more[data-next]` link, for `static/scroll.js`). 60 cards per page; without JS the next link is a plain full page.
- Index (`src/index.rs` + `src/index/`): `FileTable` (one `FileRecord` per file, stable `FileId` while the path is unchanged), folder nodes with ids pre-sorted by name/added/size and cached count, cover, newest, total size; `ChangeFeed` publishes Added/Removed/Changed batches with generations; `page.rs` has orders, positions and cursors (pages never repeat or skip items that exist throughout). Names sort by `text::SortKey` (ICU collation, numeric).
- `view()` builds the item page incl. prev/next siblings from the cached directory
  files; the selected media file and its size are still checked on disk.
- `/file` = inline; `/download` = same plus `Content-Disposition: attachment; filename="<ascii fallback>"; filename*=UTF-8''<pct-encoded>`.
- `/thumb` and `/preview` share one handler (`thumbnail`, differing only in `thumbs::Variant`). Whether a stored cover exists comes from the cached snapshot; its bytes are only read from the file (via a loader passed to `Thumbs::get_with`) on a cache miss. Retried without the cover if that fails. Both set `Cache-Control: public, max-age=86400` (owner: content is fine to cache publicly).

### library.rs
- `Library::new(root)` creates `pro/` and `amateur/`, canonicalizes root,
  then starts `LibraryIndex` (initial scan must succeed before serving requests).
- `safe_join(rel)`: rejects empty segments, segments starting with `.`, `\`, NUL. Symlinks inside the library are followed on purpose (only the owner can create them).
- `media_file(rel)`: first segment must be `pro` or `amateur`, extension must be a known media type, must be a file.
- `list(rel)` → `Listing { dirs: Vec<DirEntry{name, rel, count, cover}>, files: Vec<FileEntry{name, rel, kind, size}> }`, sorted case-insensitively. Reads the shared index; no per-request recursive walk.
- `siblings(parent)` returns direct media files in the cached order for prev/next navigation.
- `stats(section)` uses indexed recursive counts and visible immediate child groups.
### index.rs
- `LibraryIndex` holds `Arc<RwLock<Catalogue>>`. Nodes are keyed by `/`-separated paths relative to `MEDIA_ROOT`; each node stores sorted direct files, child directory keys, recursive media count, and selected cover.
- Startup: register a recursive `notify::RecommendedWatcher` before the initial full scan so startup events are queued; a successful full scan is required to start the app. Watcher setup failure logs a warning and leaves hourly reconciliation available.
- One dedicated `media-index` worker owns all directory walks, avoiding duplicate scans across simultaneous requests. Events are collected for 500 ms, then affected parent directories are deduplicated; ancestor refreshes subsume descendants.
- Incremental refresh scans affected subtrees off-lock, replaces their nodes, and recomputes ancestor counts/covers. Successful changes from one batch are committed under a single write lock. A deleted directory triggers a scan of its parent to remove stale children; other I/O failures retain previous entries.
- Full reconciliation runs every **60 minutes** (or on watcher errors / root events). It scans a fresh catalogue off-lock and swaps it in only after a complete successful scan. An unsuccessful scan retains the last good snapshot. A watcher-error-triggered reconciliation resets the hourly timer; no adaptive scheduling or automatic watcher recreation.
- Ignore filesystem access events (e.g. reads/streams). File and directory changes can arrive late or be missed on NFS/SMB; periodic reconciliation is the fallback. Updates are eventually consistent, **not immediate on every HTTP request**.
- `scan()` follows symlinks and stops descending after depth 16. It ignores dot-prefixed entries and non-UTF-8 names; unsupported files are not indexed. The depth limit is not full symlink-cycle detection.
- The index is **in memory only**, not persisted across restarts; startup always rescans. No eviction or maximum index size is implemented.

### janitor.rs
- Every cache file is named after its inputs, so one is current iff its name can be derived from an indexed file's current stamp. `janitor::run` (startup + hourly, blocking) deletes everything else in `CACHE_DIR/thumbs` once it is 2 h old (index lag on network mounts), expired `.failed` markers, temp files older than 1 h and staged covers past their TTL, and drops records of files no longer indexed from `CACHE_DIR/meta.json`.
- An empty index prunes nothing (unmounted media drive must not wipe the cache).
- Needs `FileEntry::stamp`, recorded by the index scan.

### thumbs.rs
- Cache key = `cachekey::Key` (XXH3-128 over length-prefixed fields, stable across Rust versions) of (path, mtime ns, size, variant tags) → `<32 hex>.jpg`; replacing a file invalidates it. `thumbs::file_name` is the pure key function the janitor reuses. Video keys also hash `VIDEO_CACHE_VERSION` and the embedded-covers setting (bump the const whenever video thumbnail selection changes; photo keys are unaffected).
- Photo thumbnails fit within 480×480; AVIF photos are made by ffmpeg (first frame, fitted like covers, never upscaled) because `image` only decodes AVIF with `avif-native` (dav1d) and ignores tile grids and `irot`/`imir`; embedded video covers also fit within 480×480 without upscaling. Generated video frames use `scale=480:-2` (width fixed at 480, so portrait frames can be taller). Semaphore of 4 bounds concurrent work. Temp file + atomic rename; unique temp names via an atomic counter.
- Source metadata and thumbnail-cache existence checks in `get()` run via `spawn_blocking` rather than directly on Tokio worker threads.
- Video: one `ffprobe -of flat=s=_` call yields `format_duration` and any video stream with `disposition_attached_pic=1` (verified for both MP4 `covr` and MKV cover attachments; ffmpeg exposes both as video streams). Order: embedded cover (`-map 0:<idx>`, fit in 480×480, never upscaled, so portrait covers stay portrait) → frame at `duration/2` (`-ss` before `-i`) → frame at 0s. Unknown duration → old fixed 5s then 0s. ffmpeg 30s / ffprobe 10s timeouts, `kill_on_drop`.
- One entry point, `Thumbs::get(src, kind, Variant, cover)`: `Still` = JPEG (photos, the player's `poster`, the no-JS/no-ImageDecoder grid fallback); `Animated` = WebP, videos only, the grid thumbnail. Both share key derivation (`cache_path`; still keys unchanged so the existing cache survives), the semaphore of 4, temp file + rename.
- Animated: frame 0 is the static image, chosen like the still (stored cover → embedded cover if `EMBEDDED_THUMBS` → frame at `duration/2`), held for two frame times; then 12 evenly spaced 0.75 s clips at 12 fps over the middle 90% (Stash's defaults). Every frame is scaled to fill and centre-cropped to 480x300 (16:10 = `.thumb`'s aspect ratio), so portrait covers/videos are cropped like the grid already did. One ffmpeg process: one `-ss … -t … -i` input per clip, `concat`, `libwebp_anim -quality 70 -compression_level 4`. Stored covers are decoded with `image` (ffmpeg can't read animated WebP) and written as a temp PNG. Fallback plan: one 9 s clip from 0 with no poster. Key includes `ANIM_KEY_TAG`, cover yes/no and the embedded setting. ~3 s for a 10 min 1080p file; ~0.5-0.7 MB.
- `fps` emits nothing for a lone frame (attached pictures have no duration), hence the poster's `loop=loop=1:size=1,setpts=N/fps/TB`.
- Client (`static/preview.js`, loaded on every page): video cards carry `data-preview` + `data-thumb` (and a `<noscript>` JPEG). When a card comes within 300 px of the viewport, the WebP is streamed (`fetch` body → WebCodecs `ImageDecoder`; Chrome 94+, Firefox 133+, Safari 27.3+), frame 0 drawn on a canvas as soon as it decodes; hover/focus plays from frame 0 after `decoder.completed`, leave redraws frame 0. No ImageDecoder or a failed preview → static JPEG + a temporary `<img>` of the WebP while hovered. Honours `prefers-reduced-motion`.
- libwebp merges identical consecutive frames, so tests measure total delay rather than frame count. ffmpeg 6 cannot decode animated WebP; tests decode with `image::codecs::webp::WebPDecoder` + `AnimationDecoder`.
- Photos have no embedded-thumbnail override on purpose: EXIF thumbnails are ~160px and worse than generating from the photo.
- Tests (`cargo test`): `ffprobe` output parser, cache-key behaviour, and end-to-end mid-frame / embedded-cover tests that build synthetic clips with ffmpeg (skipped if ffmpeg is absent, unless `PORNVAULT_REQUIRE_FFMPEG` is set: then they fail. the dev shell, and so CI, sets it; see `src/testutil.rs`).
- Failures are logged and return 404 (the UI shows a striped placeholder). A failed generation leaves an empty `<key>.<ext>.failed` marker; it isn't retried for 24 h (`FAILURE_TTL`) unless the file changes (new key). A missing ffmpeg is not recorded.

### views.rs
- `page()` layout (includes the standard RTA adult-content meta label), `home()`, `browse()`, `item()`, `not_found()`.
- `url(prefix, rel)` percent-encodes each segment; all text goes through maud escaping.
- Headings adapt: Pro root = "Studios", deeper = "Sub-studios"; Amateur root = "People", deeper = "Collections".

### Index tests
- `src/index/tests.rs`: deterministic in-memory tests for counts, covers, sorting, subtree replacement, ancestor propagation, scan-request coalescing, synthetic `notify` events, cached sibling navigation, and concurrent readers / atomic snapshot publication.
- `src/index.rs` also contains filesystem-backed tests for initial scanning, refresh, directory removal and failed reconciliation, using temporary directories with placeholder bytes (not real media).
- Run `cargo test index` for index tests, or `cargo test` for the complete suite. These tests do **not** establish actual NFS/SMB watcher reliability or exercise the HTTP routes.
## 6. Verified behaviour (tested 2026-12-14 against generated placeholder media)

- All pages return 200; unknown folders 404.
- Names with spaces, `#`, `&`, and non-ASCII (e.g. `Ünï Person/ünï.jpg`) work end to end.
- Path traversal attempts (`..`, `%2e%2e`, encoded slashes, dotfiles, non-media files, files outside the two sections) all return 404.
- `Range` requests return 206 with correct `Content-Range`.
- Download header correct for ASCII and Unicode names.
- Thumbnails generate for jpg, png and mp4 (including a 2s clip via the 0s fallback) and are cached.

### How to re-create test media (no real content needed)

```sh
M=/some/dir/media
mkdir -p "$M/pro/Example Studio/Sub Studio A" "$M/amateur/Example Person"
ffmpeg -v error -y -f lavfi -i testsrc=duration=8:size=640x360:rate=15 -pix_fmt yuv420p "$M/pro/Example Studio/clip.mp4"
ffmpeg -v error -y -f lavfi -i testsrc2=size=800x600:rate=1 -frames:v 1 "$M/amateur/Example Person/photo.jpg"
MEDIA_ROOT=$M CACHE_DIR=/some/dir/cache BIND=127.0.0.1:3111 cargo run
```

Use only synthetic/placeholder media when testing in a chat sandbox.

## 7. Known limitations

- No authentication or age gate. Binds to localhost by default. **Put it behind a reverse proxy with auth before exposing it.**
- Initial indexing blocks server startup; index state lives only in process memory. A large or unavailable media root can delay or prevent startup.
- Network mounts may not emit usable `notify` events; otherwise missed changes may remain invisible until the hourly reconciliation. The watcher is not automatically recreated if it stops working.
- Full reconciliation walks the tree and reads metadata; it does not reuse unchanged subtree scans. File-serving routes still validate the requested file on disk.
- The watcher and background worker do not guarantee instant updates or detect every transient change. Symlink loops are bounded by depth, not tracked by inode/device.
- Home page has no "latest additions".
- Thumbnail and indexing tests exist (pure in-memory tests, proptest model tests, a few filesystem-backed index tests) plus HTTP route tests for browsing; no real filesystem-notification integration tests yet.

## 8. Roadmap (suggested order)

1. **Auth** (HTTP basic auth via a tower layer, or login page + sessions) — next step discussed.
2. ~~Natural sort; pagination for big folders.~~ Done (cursor paging with infinite scroll).
3. ~~Search (by studio/person/filename).~~ Done (`/search`, plan steps 6+7).
4. Improve the existing in-memory index if profiling warrants it (watcher recovery, reconciliation efficiency, and network-mount behavior); do not reintroduce per-request scans.
5. Latest-additions row on the home page.
6. HTTP route and real filesystem-notification integration tests (axum `Router` + `tower::ServiceExt::oneshot`, temporary media library).
8. Optional: person/studio cover override (e.g. a `cover.jpg` in the folder), sprite/hover previews for video. A black/blank mid-frame is not detected (could try ffmpeg's `thumbnail` filter).

## 9. Legal/operational reminder (owner has been told)

If publicly hosted: US 2257 record-keeping and state age-verification laws may
apply, amateur content needs documented consent and age for everyone featured,
and hosting unlicensed studio content with direct downloads is copyright
exposure. Don't commit media to git (`.gitignore` already excludes `/media`,
`/cache`, `/target`).

## 10. Git

The assistant has no repo access; use the patch workflow in section 2.

## 11. Metadata feature (info panel + editor), added 2026-12-17

Code: `src/meta/` — `model` (common `Metadata`/`FileInfo`/`Snapshot`), `normalize` (declarative
per-format read-priority tables; first read key = the single canonical write key), `video/{mp4,mkv,info}`
(schemas, cover conventions, verification; the container work is in `crates/tagpatch`, see below),
`photo/*` (JPEG/PNG; WebP/AVIF `unimplemented!()`, never dispatched because `is_implemented()` is false),
`cover` (ingest -> WebP), `cache` (the metadata store: one `CACHE_DIR/meta.json`, a record per file with stamp, date added and snapshot/error; loaded at startup, flushed atomically and debounced),
`worker` (`MetadataWorker`: the background pass, the only reader of files for metadata; own thread, change events before scans; the status panel's `metadata` task), `derived` (studio chain, collection chain and folder performer from the path; never stored),
`stage` (reflink-first working copy via `reflink-copy`, copy fallback behind a `statvfs` space check, `patch()` that writes only changed 4 KiB windows),
`store` (no locks: temp file + verify + fsync + atomic rename, etag + last-look stamp conflict check, staged covers),
`auth` (seam: `Principal`, `Policy`, CSRF header guard; no real auth), `api` (JSON routes).

Metadata is never read on request (2026-12-17). Pages and the API look files up in the store; a file without a
record for its current stamp is "pending" (the item page says so and nudges the worker; `GET /api/meta` is 503),
a read error is "unreadable" (shown on the item page, 422) and retried when the file changes or a scan is
triggered by hand. Date added = birth time (else mtime) when first seen under that path, carried over by edits.
`Library::follow_metadata` connects the two: the catalogue's change feed sends `Seen`/`Gone` to the worker, and every
store change updates the catalogue's `FileRecord.meta` and `added` (release-date and date-added sorting). The index
seeds date added for new files from `MetaCache::added`. Search (`SearchService::follow`) indexes the catalogue's
records by `FileId` and follows the same change feed, so files, edits and finished reads reach search without polling;
it pages with the catalogue's `SortBy`/`Direction`/`Cursor` (keys built in the requested direction, names A to Z on ties).

Decisions (owner-approved unless marked): MP4 + MKV only; photos via XMP (EXIF/PNG text are read-only fallbacks);
the original is never modified (edits patch a staged copy, then rename); per-path locks were removed on request (the rename is the atomic step; etag + a stamp check right before it catch concurrent edits, with a microsecond window left between that check and the rename); libraries only (mp4ameta for MP4 *reading*, own MP4 `ilst` patcher for writing, mkv-element + own EBML layer, xmpkit, mp4parse, webp, kamadak-exif);
covers are WebP (static or animated, uploads capped at 128 MiB and ingested two at a time, transcoded from PNG/JPEG, no frame-from-video covers).
Clearing a video field removes its whole fallback chain; a photo field whose fallback lives in read-only EXIF/PNG
text cannot be cleared (the API says so).
**Open / flagged to owner**: MP4 `covr` cannot hold WebP, so a WebP cover is in the private atom
`----:com.pornvault:cover` (other players don't show it); MKV cover is attachment `cover.webp` (matroska.org only
lists jpg/png names, so some players may ignore it). MP4 description is written to `desc`; older `©cmt` stays but is shadowed.
Wear design (2026-12-17): MP4 writes `ilst` + a `free` pad inside `meta` (first fit = same size, otherwise grow by 32 KiB
once, no pad when `moov` is last); MKV rebuilt elements (SeekHead/Tags/Attachments) are followed by a Void that absorbs size
changes (16 KiB pad when they do not fit). Plan = list of Pieces; if every unchanged `Src` piece keeps its offset the edit is a
patch of a staged copy, else a full rewrite. Measured on a loop btrfs (100 MB files, device writes after sync): ~0.45 MB per edit
once padded vs ~102 MB for the first edit of an unpadded faststart MP4 / MKV. `std::fs::copy` also cloned on that kernel
(6.18), but that is not guaranteed, hence the explicit `FICLONE`. Not handled: MP4 with `moof`/`sidx` behind a `moov` that must
grow (refused with 415), QuickTime-style `meta` without version/flags (refused), MKV cover swaps when other attachments follow
the cover (they shift -> one rewrite), mkvmerge-made files were not available for testing (ffmpeg-made only).
Known limits: xmpkit cannot write JPEG XMP > ~64 KB (extended XMP) or touch compressed PNG XMP, and reads whole
files into memory for photos; photos and first-time MP4/MKV growth write a whole file (needs free space = file size when
reflinks are unavailable).
Env: `EDITING=on|off|auto` (auto = only for loopback `BIND`), `REFLINK=on|off` (default on).

**`crates/tagpatch`** (workspace member, `publish = false`, since 2026-12-17): the byte-level MP4 `ilst` and Matroska
Tags/Attachments/title writers, moved out of `src/meta/video`. Input `Read + Seek` + a key-level `Edit`, output a `Plan`
(`Piece::Bytes` / `Piece::Src`); no paths, no app types. The app keeps schemas, normalisation, cover naming
(`----:com.pornvault:cover`, `cover.*` attachments), verification and execution (`Stager::execute`: in-place plans patch a
staged copy, others stream into a `create_new` file). mp4ameta stays the independent MP4 read-back check. Limits against
hostile files: `MAX_CHILDREN` (4M boxes/elements per list), `MAX_PADDING` (1 GiB), `mem_limit` (512 MiB, a total budget
for MKV). Tests: `cargo test -p tagpatch` (synthetic files + independent readers in `tests/common`, hostile inputs in
`tests/hostile.rs`; fuzz targets in `crates/tagpatch/fuzz`, run with `cargo fuzz run mp4` or `mkv` from `crates/tagpatch` inside `nix develop .#nightly`, or `cargo +nightly fuzz run …` with rustup). Open: quick-xml 0.40 via xmpkit 0.1.6 has two DoS advisories (RUSTSEC-2026-0194/0195), no fixed xmpkit yet.
