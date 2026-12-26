# Developer documentation

These pages explain how Lewdex is put together: how its parts fit together
and why. They give the big picture and point into the code. The details live
in the module documentation (`cargo doc --workspace --open`), which is written
to be read and is kept accurate by CI (rustdoc warnings fail the build).

For what Lewdex does and how to run it, see the [README](../README.md).

| Page | What it covers |
|---|---|
| [Architecture](architecture.md) | The process, startup, the catalogue and its change feed, and who follows it |
| [Storage](storage.md) | `CACHE_DIR` and `STATE_DIR`, the `vaultfile` formats, and every file Lewdex writes |
| [HTTP](http.md) | The middleware stack, route groups and access, errors, static assets and rate limits |
| [JSON API](api.md) | `/api/v1`, for writing another frontend: tokens, lists, files and playback |
| [Authentication](auth.md) | `vaultauth`: accounts, sessions, app tokens, guest passes and signed links |
| [Background work](background-work.md) | The task registry, the pass engine, ffmpeg slots, thumbnails and the janitor |
| [Metadata](metadata.md) | Reading and writing tags, the edit pipeline, `tagpatch`, covers and content IDs |
| [Search](search.md) | The inverted index, query parsing, matching, scoring and paging |
| [Recommendations](recommendations.md) | Similarity families, `mediasig`, More like this and For you |
| [Development](development.md) | The dev shell, tests, lints, fuzzing, benchmarks, CI and releases |
| [UI conventions](ui-conventions.md) | Which Beer CSS element to use for what |

## The code at a glance

Lewdex is one binary (the `lewdex` package at the repository root) and a few
workspace crates under `crates/`. The crates hold the parts that don't need
to know about the app: they have their own tests, and some of them their own
README.

```mermaid
flowchart TD
    app["lewdex (src/)"]
    vaultauth["vaultauth<br/>accounts, sessions, passes, links"]
    tagpatch["tagpatch<br/>MP4 / Matroska tag writer"]
    mediasig["mediasig<br/>visual and audio signatures"]
    vaultfile["vaultfile<br/>snapshot and log formats"]
    statedir["statedir<br/>the private state directory"]
    vaultclock["vaultclock<br/>the wall clock behind a trait"]
    app --> vaultauth & tagpatch & mediasig & vaultfile & statedir & vaultclock
    vaultauth --> vaultfile & statedir & vaultclock
    statedir --> vaultfile
```

Two more crates are only for tests: `vaulttest`, the one way tests send a
request through a router, and `testmedia`, builders for MP4 boxes and
Matroska elements written independently of `tagpatch`.

| Crate | README |
|---|---|
| `tagpatch` | [crates/tagpatch](../crates/tagpatch/README.md) |
| `mediasig` | [crates/mediasig](../crates/mediasig/README.md) |
| `vaultfile` | [crates/vaultfile](../crates/vaultfile/README.md) |

### Modules of the app

| Module | What it holds |
|---|---|
| `main.rs` | `App::open` (builds every store and pass), the router, page handlers |
| `api` | The JSON API for other frontends, `/api/v1` |
| `cli` | The command line: `serve`, `create-admin`, `settings` |
| `settings` | Every environment variable, parsed once at startup |
| `sections` | `section.toml` definitions and who may see each section |
| `library`, `index` | The catalogue: the file table, folder nodes, paging, sidecars, the change feed, the watcher |
| `pass` | The engine every per-file background pass runs on |
| `meta` | Reading and editing metadata, the metadata store, the JSON API |
| `mediaid` | Content IDs: hashing the media payload of every file |
| `similarity` | The "Similarity features" pass and its store |
| `recommend` | More like this and For you |
| `search` | The search index, query language and `/search` |
| `userdata` | Likes, the orgasm log, watch history and preferences |
| `trash` | Deleting files into the trash, the trash page, restoring and deleting for good |
| `thumbs`, `thumb_jobs` | The thumbnail cache and how a file becomes a thumbnail |
| `ffmpeg`, `slots` | Running ffmpeg and ffprobe, and the two-priority semaphore for them |
| `tasks` | The background task registry and the status panel API |
| `janitor` | Removes cache entries the library no longer needs |
| `http` | Route groups and access, error replies, static assets |
| `security`, `limits` | The `Host` guard, response headers, rate limits and stream pacing |
| `views`, `beer` | maud templates and the vendored Beer CSS |
| `text` | ICU4X case folding, collation keys and tokenisers |
| `flushed`, `generation`, `cachekey`, `clock` | Small shared pieces: a value written out now and then, "something changed" counters, stable cache key hashing, and time behind traits |
| `route_tests` | HTTP-level tests through the real router |
