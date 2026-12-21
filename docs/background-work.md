# Background work

Anything slow happens off the request path: scanning, reading metadata,
hashing, extracting similarity features and making thumbnails. Admins watch
it, and start some of it, from the status panel (the icon at the top right).

## The task registry

[`src/tasks`](../src/tasks/mod.rs): anything long-running implements
`BackgroundTask` (an ID, a label, a `TaskStatus`, an optional detail line) and
is registered in the `TaskRegistry` at startup (`task_registry` in
[`main.rs`](../src/main.rs)). Each task keeps its status in a `StatusCell`;
the registry, the API and the header icon only ever read it.

| Task ID | What it is | Run by hand |
|---|---|---|
| `library-scan` | The catalogue's initial scan, watcher updates and hourly reconciliation | |
| `watcher` | The filesystem watcher, or why it is unavailable | |
| `rescan` | A full library rescan | ✓ |
| `thumbnails` | Thumbnail requests: active, queued, failed | |
| `thumbnail-backfill` | "Generate all thumbnails" | ✓ |
| `metadata` | The metadata pass | ✓ |
| `media-ids` | The content-ID pass | |
| `similarity` | The similarity features pass | ✓ |
| `search-index` | The search index following the catalogue | |

A task a user may start returns `triggerable() == true` and implements
`trigger()`. Per-file work is never triggerable on its own.

The admin API ([`tasks/api.rs`](../src/tasks/api.rs)):

| Route | What it does |
|---|---|
| `GET /api/status` | A JSON snapshot of every task |
| `GET /api/status/events` | Server-sent events: the snapshot now and on every change |
| `POST /api/tasks/{id}/run` | Starts a triggerable task: 202, or 409 if it is already running |

The event stream polls the registry once a second, and only while somebody
is watching.

To add a task: implement `BackgroundTask` (or, for per-file work, `Pass`,
below), register it in `task_registry`, and add a route test if it can be
triggered.

## The pass engine

Four passes do per-file work: metadata, content IDs, similarity features and
the thumbnail backfill. They all run on one engine,
[`src/pass.rs`](../src/pass.rs). A `Pass` says three things:

* `wanted`: what jobs a file needs, if any;
* `run`: do one job (off the engine's thread, as many at once as the pass
  allows);
* `commit`: record the result.

The `Engine` owns everything else: its own thread, two queues, concurrency,
the status cell, flushing the store while busy and when the queues run dry,
following the catalogue, and rescans by hand.

```mermaid
flowchart LR
    feed["Change feed"] -- "changed files" --> front
    view["Someone is looking<br/>at this file"] --> front
    handoff["Another pass<br/>hands a job over"] --> front
    feed -- "first batch<br/>(the whole library)" --> back
    manual["Run by hand"] --> back
    feed -- "removed files" --> gone["Pass::gone<br/>applied at once"]
    front[["front queue<br/>(deduplicated)"]] --> engine{{"Engine"}}
    back[["back queue"]] --> engine
    engine --> run["Pass::run"] --> commit["Pass::commit"]
    commit -. "now and then" .-> flush["Pass::flush"]
```

The front queue always goes first and holds each job once
(`Pass::key`). The back queue isn't deduplicated, because `run` finds a file
that is already up to date cheaply: every pass starts by comparing the file's
**stamp** (mtime and size) with what its store has. Removals skip the queues,
so a moved file's old path is gone before its new one is looked at.

How the passes feed each other:

```mermaid
flowchart LR
    cat["Catalogue"] --> meta["metadata"]
    cat --> ids["media-ids"]
    cat --> feat["similarity"]
    ids -- "each new content ID" --> feat
    ids -- "each new content ID" --> cat
    meta -- "via the metadata store" --> cat
```

* **metadata** ([`meta/worker.rs`](../src/meta/worker.rs)) is the only place
  media files are read for metadata. A scan first gives every new file a
  pending record (a stat each), so date added is known for sorting within
  moments, then reads them. A result is committed only if the file is still
  the version that was read, checked under the store's lock, so a stale read
  never overwrites an edit.
* **media-ids** ([`mediaid/worker.rs`](../src/mediaid/worker.rs)) hashes the
  media payload of each file (see [Metadata](metadata.md#content-ids)) and
  hands each new ID to the catalogue and to the similarity pass.
* **similarity** ([`similarity/worker.rs`](../src/similarity/worker.rs))
  extracts a `mediasig` signature per content ID (see
  [Recommendations](recommendations.md#mediasig)). It takes hand-offs from
  the ID pass first and walks the rest of the library behind them. A file
  that fails is retried after a day, or at once when the task is run by hand.
* **thumbnail-backfill** ([`thumb_jobs.rs`](../src/thumb_jobs.rs)) only runs
  when triggered, and makes every still and preview the site shows that isn't
  cached yet.

## ffmpeg and slots

[`src/ffmpeg.rs`](../src/ffmpeg.rs) is the one way to run `ffmpeg` and
`ffprobe`: a time limit, the child killed when the future is dropped, and the
reason for a failure taken from stderr.

ffmpeg work is limited by [`slots`](../src/slots.rs), a counting semaphore
with two queues. A freed slot goes to the oldest `Viewing` waiter first, and
to `Background` waiters only when nobody is waiting to view.

| Slots | Size | Used by |
|---|---|---|
| still | `THUMB_JOBS` | Stills at `Viewing`; the backfill and similarity features (at most `SIMFEAT_JOBS` of them) at `Background` |
| preview | `PREVIEW_JOBS` | Animated previews |
| guest | `GUEST_THUMB_JOBS` | Stills and previews only guests and signed-link holders wait for. A signed-in viewer joining such a job moves it to the still or preview slots; background work joining it races both |

So a thumbnail someone is waiting for always takes the next free slot, however
much background work is queued.

## Thumbnails

[`src/thumbs.rs`](../src/thumbs.rs) is a lazy cache: a thumbnail is made the
first time `/thumb` or `/preview` asks for it, then served from
`CACHE_DIR/thumbs`.

```mermaid
flowchart TD
    req["/thumb/path"] --> cached{"in the cache<br/>under its current key?"}
    cached -- yes --> serve["Serve it"]
    cached -- no --> failed{"failed recently?<br/>(.failed marker, 24 h)"}
    failed -- "yes, from a stored cover" --> nocover["Try again<br/>without the cover"]
    failed -- yes --> r404["404: the card<br/>shows no picture"]
    failed -- no --> stale{"an older thumbnail<br/>of this file?"}
    stale -- yes --> serveold["Serve it now,<br/>make the new one"]
    stale -- no --> make["Wait for a slot,<br/>make it, serve it"]
```

* A **still** is a JPEG. Photos are decoded with `image` (AVIF goes through
  ffmpeg). For videos the source is, in order: a cover set in the editor, the
  cover art embedded in the file (unless `EMBEDDED_THUMBS=off`), a frame from
  the middle, the first frame.
* A **preview** is an animated WebP of evenly spaced clips at the video's
  own aspect ratio (the page crops it, never the server), or the preview
  stored in the file, copied out as it is.
* An edit changes a file's stamp and so its keys. `Thumbs::carry_over` moves
  its thumbnails to the new keys (an edit here never changes the pictures
  inside a video, unless it changed the cover), and every thumbnail is also
  linked under a stamp-free "latest" key that is served while a missing one
  is made.

## The janitor

[`src/janitor.rs`](../src/janitor.rs) runs hourly and deletes what no file in
the catalogue can account for any more:

* thumbnails and failure markers whose name no current file derives;
* staged cover uploads older than their lifetime;
* temporary files left by a crash.

An orphan is only deleted once it is two hours old, because the catalogue can
lag behind the disk (on network filesystems, by up to the hourly
reconciliation). An empty catalogue prunes nothing: that is what an unmounted
drive looks like. The per-file stores aren't swept here; their passes drop
records the catalogue reports gone.
