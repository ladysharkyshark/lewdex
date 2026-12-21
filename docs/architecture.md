# Architecture

Lewdex is one process: an axum server on a tokio runtime, plus a handful of
plain threads that do the slow work in the background. There is no database.
The media files are the source of truth, everything that can be derived from
them is a cache, and the little that can't is kept in a private state
directory (see [Storage](storage.md)).

```mermaid
flowchart LR
    subgraph disk["On disk"]
        media[("MEDIA_ROOT<br/>the library")]
        cache[("CACHE_DIR<br/>derived, rebuildable")]
        state[("STATE_DIR<br/>accounts, user data")]
    end
    subgraph process["lewdex serve"]
        http["HTTP<br/>axum + maud"]
        catalogue["Catalogue<br/>file table + folders"]
        passes["Background passes<br/>metadata, IDs, features, thumbnails"]
        derived["Search index<br/>Recommender"]
        auth["vaultauth"]
        userdata["User data"]
    end
    media -- "scan + watch" --> catalogue
    catalogue -- "change feed" --> passes & derived
    passes -- "read" --> media
    passes -- "results" --> cache
    passes -- "metadata, content IDs" --> catalogue
    http --> catalogue & derived & auth & userdata
    http -- "edits" --> media
    auth & userdata --> state
```

## Startup

`main` parses the command line ([`src/cli.rs`](../src/cli.rs)); with no
command, or `serve`, it reads every setting
([`src/settings.rs`](../src/settings.rs), which stops startup on any value it
can't use) and calls `App::open` in [`src/main.rs`](../src/main.rs). The order
there matters:

1. Remove temporary files a crash left in `CACHE_DIR`.
2. Open the **metadata store** first, so the first scan already knows each
   file's date added.
3. Read the **sections** (each top-level folder's `section.toml`).
4. Start the **catalogue**: a first full scan of the sections, then a
   watcher thread.
5. Open `STATE_DIR` (taking its lock, so a second server on the same
   directory fails here), then **vaultauth** and the **section visibility**.
6. Start the **passes**: metadata, then the thumbnail cache, the content-ID
   store, the similarity features, and the content-ID pass.
7. Make the catalogue's records **mirror the stores** (metadata, date added,
   content ID), and have every pass **follow** the catalogue.
8. Open the **user data**, and hook it to vaultauth (a removed account takes
   its data with it; preferences go on the account page).
9. Start the **recommender** and the **search index**, both following the
   catalogue, and build the **task registry**.

`serve` then spawns the periodic jobs (limiter pruning, the status event
stream, the cache janitor), builds the router, binds `BIND`, and logs the
first-admin link when there are no accounts. On shutdown (Ctrl-C or SIGTERM)
requests in flight finish, and the metadata and content-ID stores are written
out.

Everything that needs a time takes a `Clock` ([`src/clock.rs`](../src/clock.rs),
from `vaultclock`), so tests can move time by hand.

## The catalogue

The catalogue ([`src/index.rs`](../src/index.rs), [`src/library.rs`](../src/library.rs))
is the in-memory picture of the library. Only its worker thread walks
directories; HTTP handlers take a short read lock and never trigger a scan.

* The **file table** ([`index/table.rs`](../src/index/table.rs)) is the only
  copy of per-file data: path, size, mtime, kind, date added, the metadata
  the store has for it, and its content ID. Everything else refers to a file
  by its `FileId`, which stays the same as long as the file keeps its path.
* **Folder nodes** hold `FileId`s in three pre-sorted orders (name, date
  added, size) and cached aggregates: count, cover, newest addition, total
  size. Listings page through them with cursors
  ([`index/page.rs`](../src/index/page.rs)), so infinite scroll never skips
  or repeats a card while the library changes.
* **Sidecars** ([`index/sidecar.rs`](../src/index/sidecar.rs)), folder
  `cover.*` images and video stills, are recorded beside the files they
  belong to and never enter the table as library items.

### Keeping up with the disk

```mermaid
sequenceDiagram
    participant FS as Filesystem
    participant W as notify watcher
    participant I as media-index thread
    participant T as File table
    participant F as Change feed
    FS->>W: create / modify / remove / rename
    W->>I: event
    Note over I: collect more events<br/>for 500 ms (debounce)
    I->>FS: rescan the affected folders
    I->>T: apply the changes
    T->>F: one Batch, new generation
    Note over I: every hour: full reconciliation<br/>(catches what the watcher missed)
```

Watching can fail (network filesystems, too many inotify watches); the
catalogue then relies on the hourly reconciliation, and the status panel says
so. A first scan that fails starts the library empty and retries a minute
later, rather than publishing half a library. An empty library is never
pruned from, because that is what an unmounted drive looks like.

## The change feed

Everything derived from the file table follows it through the change feed
([`index/feed.rs`](../src/index/feed.rs)). Every change to the table is
published as one `Batch` with a new generation number. A follower's first
batch is the whole table; after that it gets every batch, in order, through an
unbounded channel that works from both async code and plain threads.

Followers hold `FileId`s, so each one acknowledges a generation once it has
applied it. A removed `FileId` is only reused once every follower has
acknowledged its removal, so nobody ever mistakes a new file for an old one.

```mermaid
flowchart TD
    table["File table"] -- "Batch (generation n)" --> feed{{"Change feed"}}
    feed --> meta["Metadata pass"]
    feed --> ids["Content-ID pass"]
    feed --> features["Similarity features pass"]
    feed --> search["Search index"]
    feed --> rec["Recommender"]
    meta -- "snapshot per file" --> store[("Metadata store")]
    store -- "metadata-to-index thread" --> table
    ids -- "content ID per file" --> table
    ids -- "new IDs (hand-off)" --> features
```

The loop in that picture is deliberate. The metadata pass reads a new file and
records its metadata in the store; the store's change goes back into the file
table's record, which is published as a new batch; the search index and the
recommender see the file's title and tags in that batch. A metadata edit
through the API takes the same route, so search and recommendations follow an
edit without anyone telling them to.

## Threads and the runtime

| Thread | What it does |
|---|---|
| tokio workers | HTTP requests. Anything that blocks (file reads, hashing, image decoding) goes through `http::reply::blocking` |
| `media-index` | Watcher events, rescans, hourly reconciliation |
| `metadata-to-index` | Copies metadata store changes into the file table |
| one per pass | Each `pass::Engine` owns a thread and runs its jobs from there (see [Background work](background-work.md)) |
| ffmpeg children | Thumbnails and similarity features, limited by `slots` |

The upkeep jobs on the runtime are the rate limiter's pruning, the status
panel's event stream (polled once a second, only while someone watches) and
the [janitor](background-work.md#the-janitor).
