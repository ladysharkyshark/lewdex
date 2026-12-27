# Metadata

[`src/meta`](../src/meta/mod.rs) reads what files say about themselves,
caches it, and edits it. The rule throughout: **the files are the source of
truth**. Metadata lives in standard tags inside the files, the store in
`CACHE_DIR` is only a cache of what was read, and pages never read a file for
metadata on demand.

| Module | What it does |
|---|---|
| `model` | The format-independent `Metadata`, `FileInfo` and `Snapshot` types |
| `normalize` | The per-format tables of which raw keys a field reads from and writes to |
| `video` | MP4 (`mp4ameta` to read, `tagpatch` to write) and Matroska (`tagpatch`) backends, and stream info |
| `photo` | JPEG and PNG backends: XMP through `xmpkit`, EXIF and PNG text as read-only fallbacks |
| `records` | The metadata store, `meta.bin` + `meta.log` |
| `worker` | The metadata pass (see [Background work](background-work.md#the-pass-engine)) |
| `derived` | Attributes that come from where a file sits (studios, the folder performer, collections) |
| `stage`, `edit` | Staging a copy and the edit pipeline |
| `cover` | Turning uploads into WebP covers |
| `api` | The JSON API |

## Fields and keys

Six fields are edited: title, performers, release date, tags, description and
source URL. Each format has one declarative table
([`normalize.rs`](../src/meta/normalize.rs), and the tables in
`video/*.rs` and `photo/schema.rs`) listing the raw keys a field is read
from, in priority order:

* **Read**: the first key with a value wins. A different value in a
  lower-priority key is shadowed, never deleted.
* **Write**: always to the first key of the list. So a value you save can
  never be hidden by an older one, and the other keys can be left alone.
  Clearing a field removes the whole list.

Backends translate between the container and a neutral `key -> values` map
and know nothing about priorities, so another field or format is more table
rows, not more code paths. The tables are in the
[README](../README.md#editing-metadata).

For photos, **XMP is the only scheme written**: it is the one standard that
holds all six fields. EXIF and PNG text are read as fallbacks, so a photo
field whose only value is in EXIF can't be cleared, and the editor says so.
WebP and AVIF photo metadata isn't implemented yet (`meta::format_for` returns
no backend for them).

Studios, collections and an amateur section's performer aren't tags at all:
they come from the path ([`derived.rs`](../src/meta/derived.rs)), and the
section type decides what each folder level means.

## The edit pipeline

[`edit.rs`](../src/meta/edit.rs) never touches the original until the very
end, and takes no locks:

```mermaid
sequenceDiagram
    participant C as Browser (editor)
    participant A as PUT /api/meta/{path}
    participant S as Stager
    participant B as Backend + tagpatch
    participant FS as Filesystem
    C->>A: metadata, cover, preview, expected_etag
    A->>A: etag still current? (else 409)
    A->>S: stage a copy
    S->>FS: reflink, or copy after a free-space check (507 if no room)
    FS-->>S: .hidden temp file beside the original
    A->>B: plan the edit
    B->>FS: patch the copy in place, or rewrite it
    A->>B: re-parse the copy: does it say what we meant?
    A->>FS: fsync the copy
    A->>FS: original's stamp unchanged? (else 409)
    A->>FS: rename the copy over the original
    A->>FS: fsync the directory
    A->>A: update the store, carry thumbnails over
    A-->>C: new snapshot and etag
```

* A crash or error at any point leaves the original byte for byte intact.
  The temp file is dot-prefixed, so the scanner ignores it, and the janitor
  cleans it up.
* Readers hold the old inode until they're done, so they see the old file or
  the new one, never a mix.
* Two edits of one file are caught by the etag the client sends and by the
  stamp check just before the rename. Writers aren't serialised: without an
  etag, two edits started in the same microseconds can both pass, and the
  later rename wins.

### Keeping writes small

The copy is a **reflink** where the filesystem has them (btrfs, XFS with
reflinks, bcachefs, ZFS with block cloning), so it shares every block with the
original ([`stage.rs`](../src/meta/stage.rs)). `REFLINK=off` skips the
explicit clone (`std::fs::copy` may still clone on its own).

[`tagpatch`](../crates/tagpatch/README.md) then describes the edit as a
`Plan`: literal bytes plus ranges to copy from the source. Media data is never
parsed or decoded. When every range keeps its offset, the plan is applied in
place, writing only the 4 KiB windows that change.

To make that the common case, both writers leave padding after the metadata:
an MP4 `free` box (32 KiB) or a Matroska `Void` element (16 KiB). The first
edit of a file without room moves the data behind the metadata once; every
edit after that fits in the padding and writes one or two blocks.

```mermaid
flowchart LR
    subgraph before["First edit (no padding yet)"]
        direction LR
        a1["ftyp"] --- a2["moov + ilst"] --- a3["mdat ..."]
    end
    subgraph after["Every later edit"]
        direction LR
        b1["ftyp"] --- b2["moov + ilst"] --- b3["free (padding)"] --- b4["mdat ..."]
    end
    before -- "rewritten once,<br/>chunk offsets updated" --> after
```

`tagpatch` is built to be safe on hostile input: no `unsafe`, no panics
(indexing, arithmetic, `unwrap` and `panic` lints are denied), bounded
memory, and it refuses a layout it can't edit safely rather than guess. Its
parsers are fuzzed (see [Development](development.md#fuzzing)).

## Covers and previews

A video holds two optional pictures, each edited on its own: the **cover**, a
still, and the **preview**, an animated WebP. The only stored codec is WebP
([`cover.rs`](../src/meta/cover.rs)): PNG and JPEG uploads are transcoded,
and an animated preview is kept untouched.

| | MKV | MP4 |
|---|---|---|
| Cover | attachment `cover.webp` | `----:com.lewdex:cover` |
| Preview | attachment `preview.webp` | `----:com.lewdex:preview` |

The MP4 `covr` atom only allows JPEG, PNG and BMP, hence the freeform atoms.
Existing `covr` art is kept, and shown when there is no WebP cover.

Uploads are staged first (`POST /api/cover-stage`, into `CACHE_DIR/staged`),
and so are covers generated from the video itself or taken from its sidecar
still (`POST /api/cover-generate/{still|animated|sidecar}/{path}`). Saving
refers to the staged image by its token.

## The JSON API

[`api.rs`](../src/meta/api.rs), in the `api` group; edits also need
`Principal::can_edit` (an admin, with `EDITING` on).

| Route | |
|---|---|
| `GET /api/meta/{path}` | `{ snapshot, etag, editable }` |
| `PUT /api/meta/{path}` | `{ expected_etag?, metadata, cover?, preview? }`; `cover` and `preview` are `keep`, `remove` or `set` with a staged token |
| `POST /api/cover-stage` | Raw image bytes (up to 128 MiB) → `{ token, cover, preview_url }` |
| `POST /api/cover-generate/{kind}/{path}` | Stage a still, an animated preview or the sidecar image |
| `GET /api/cover-stage/{token}` | The staged image |
| `GET /cover/{path}`, `GET /cover-preview/{path}` | The stored pictures |

Errors: 400 invalid input, 403 not allowed, 404, 409 the file changed,
415 unsupported type, 422 unreadable file, 503 the metadata pass hasn't read
the file yet, 507 no room to stage the edit.

## The metadata store

[`records.rs`](../src/meta/records.rs): one record per library file, holding
its path, when it was first seen, and its `MetaState` (pending, the snapshot,
or the read error) with the stamp it is for. **Date added** is the file's
birth time, else its mtime, when the library first sees it, and edits keep
it.

The store follows the catalogue through the metadata pass and feeds it back:
its changes are copied into the file table's records, from where search and
the recommender pick them up (see
[Architecture](architecture.md#the-change-feed)).

## Content IDs

Per-user data (likes, the log, watch history) must stay with a video through
renames, moves and tag edits, so it is keyed by a **content ID**
([`src/mediaid`](../src/mediaid/mod.rs)): XXH3-128 of the file's media
payload, with the metadata left out.

| Format | What is hashed |
|---|---|
| MP4, MOV, M4V | The body of every top-level `mdat` box |
| MKV, WebM | Every Cluster child except Position, PrevSize, Void and CRC-32 |
| JPEG | From the first SOS on: every segment except APPn and COM, and the entropy-coded data |
| PNG | The data of every `IDAT` and `fdAT` chunk |
| Anything else, or a file that doesn't parse | The whole file |

What is hashed is fixed: users' data and [API clients](api.md#items) keep
these IDs, so a change to the table would orphan what they saved.

Tag edits and renames keep the ID; a re-encode or remux gets a new one. Two
files with the same payload share an ID. The `media-ids` pass hashes each
file once and keeps the results in `CACHE_DIR/ids.bin`; a moved file with the
same stamp keeps its ID without being read again. A file someone needs an ID
for right now (to like it, say) is hashed on the spot with `IdPass::ensure`.
