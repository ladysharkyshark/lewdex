# Storage

Lewdex keeps three kinds of data, each in its own directory:

| Directory | Holds | If it is lost |
|---|---|---|
| `MEDIA_ROOT` | The library. Lewdex writes here only when an admin saves a metadata edit or deletes a file (a rename into `TRASH_DIR`, by default `MEDIA_ROOT/.trash`; see [`trash`](../src/trash.rs)) | It's your library: back it up |
| `CACHE_DIR` | Everything derived from the media: thumbnails, metadata, content IDs, similarity signatures, staged cover uploads | Rebuilt in the background |
| `STATE_DIR` | What can't be derived: accounts, sessions, guest passes, section visibility, each user's likes, log, history and preferences | Gone: back it up |

`STATE_DIR` must not overlap either of the others; the server refuses to start
if it does. The rule that decides where something goes: if it can be worked
out again from the media files, it belongs in `CACHE_DIR`, and the code must
cope with it being missing.

## Every file

```text
CACHE_DIR/
  thumbs/                    thumbnails and failure markers, named by cache key
  staged/                    cover uploads waiting for the editor's Save
  meta.bin, meta.log         metadata store (journal)
  ids.bin                    content ID store (snapshot)
  features.bin, features.log similarity signatures (journal-like, see below)

STATE_DIR/                   0700, locked while the server runs
  auth/
    users.json               accounts
    passes.json              guest passes
    tokens.json              app tokens, by hash
    sessions.bin, sessions.log   live sessions (journal)
    link.key                 HMAC key for signed media links
  sections.json              who may see each section
  users/<user id>/
    ratings                  likes and dislikes (snapshot)
    orgasms                  the orgasm log (log)
    history, history.log     watch history (journal)
    prefs                    preferences (snapshot)
```

| File | Module | Format |
|---|---|---|
| `meta.bin` + `meta.log` | [`meta::records`](../src/meta/records.rs) | `vaultfile` journal of `(path, first seen, MetaState)` |
| `ids.bin` | [`mediaid::store`](../src/mediaid/store.rs) | `vaultfile` snapshot of `(path, stamp, id)`, sorted by path |
| `features.bin` + `features.log` | [`similarity::store`](../src/similarity/store.rs) | Snapshot written only at startup; every new signature or failure is appended to the log |
| `thumbs/*` | [`thumbs`](../src/thumbs.rs) | JPEG stills and animated WebP previews |
| `auth/users.json`, `auth/passes.json`, `auth/tokens.json`, `sections.json` | `vaultauth`, [`sections`](../src/sections.rs) | JSON through `statedir::JsonDoc` |
| `auth/sessions.*` | `vaultauth::sessions` | `vaultfile` journal |
| `users/<id>/*` | [`userdata`](../src/userdata/mod.rs) | `vaultfile` snapshots, logs and journals |

The few JSON files are small, rarely written, and pleasant to read when
something goes wrong. Everything that is large or written often is binary
(issue #37).

## vaultfile

[`crates/vaultfile`](../crates/vaultfile/README.md) defines every binary file
Lewdex writes. There are two containers, plus a pairing of them:

```text
snapshot  [header 16 B][body: postcard(value) ....................][check u64]
log       [header 16 B][len u32|body|check u32][len|body|check]...
```

* The **header** names the store (an 8-byte magic), the container revision,
  the container type (snapshot or log) and the store's schema version. A file
  of the wrong store, type or version is refused with a typed error, never
  decoded into nonsense.
* A **snapshot** holds one value, checked as a whole (XXH3-64), and is always
  replaced atomically.
* A **log** is a sequence of frames, each checked on its own, so a crash in
  the middle of an append loses that append and nothing before it. A damaged
  frame hides itself and every frame after it, and the next append cuts them
  off.
* A **journal** is a snapshot of every record plus a log of changes since. A
  change costs one appended frame; once the log outgrows the snapshot, the
  two are folded into a new snapshot.

```mermaid
flowchart LR
    change["A record changes"] --> append["Append one frame<br/>to the .log"]
    append --> big{"log bigger<br/>than snapshot?"}
    big -- no --> done["Done"]
    big -- yes --> fold["Write a new snapshot<br/>of every record"]
    fold --> trunc["Start an empty log"]
    trunc --> done
```

The byte-level specification is the crate documentation
(`cargo doc -p vaultfile --open`, section *Format*), and
`crates/vaultfile/tests/format.rs` pins every rule in it to literal bytes.

### Writing files safely

All files are replaced the same way (`vaultfile::write_atomic`, or `scratch`
then `persist` for a file something else writes): write a temporary file in
the same directory, `fsync` it, rename it over the old one, and `fsync` the
directory. A crash leaves the old file or the new one, never a torn one. It
can leave a temporary file behind, named with `vaultfile::TEMP_PREFIX`; the
server removes those from `CACHE_DIR` and `STATE_DIR` at startup.

[`statedir`](../crates/statedir/src/lib.rs) adds the rules for `STATE_DIR`:
directories are `0700` (an existing one that is more open is tightened),
files are `0600`, names can't escape the directory, and an exclusive lock is
held for the life of the server.

### Changing a format

Lewdex is pre-alpha: there are no migrations and no readers for old formats.
To change what a store holds, bump its `Store` version. A file with another
version is refused, and the store starts empty: a cache rebuilds itself,
and state (user data, sessions) starts over. Add a test that an older version
is ignored, like the ones in `meta::records` and `userdata::ratings`.

## The caches and their keys

A cache entry is named after exactly what it was made from
([`cachekey`](../src/cachekey.rs): XXH3-128 over an explicit byte encoding,
so the name is the same on every build). A thumbnail's key covers the file's
path, mtime and size, the setting that chose its source, and its size. So an
entry is current exactly when its name can still be derived from a file the
catalogue knows, and anything else is an orphan for the
[janitor](background-work.md#the-janitor).

The per-file stores (metadata, content IDs, features) are keyed differently:
by path with a **stamp** (mtime and size), or by content ID. Their passes keep
them in step with the catalogue, dropping a file's record when the catalogue
reports it gone.

Most stores are kept in memory and written out now and then by
[`flushed::Flushed`](../src/flushed.rs): writers mark the value changed, and a
background flush writes it only if something did, retrying next time if the
write fails.
