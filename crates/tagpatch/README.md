# tagpatch

Edit the tags and attachments of MP4 and Matroska files without re-muxing.

`tagpatch` reads only the metadata structures of a file, works out the new
bytes, and returns a **plan**: the complete output as a list of literal bytes
and ranges to copy from the source. Media data is never decoded or loaded into
memory, and everything the edit does not touch is kept byte for byte.

| Format | What can be edited |
|---|---|
| MP4, M4V, M4A, MOV | iTunes-style items in `moov/udta/meta/ilst` |
| Matroska, WebM | global `Tags`, `Attachments`, the Segment `Title` |

## Example

```rust,no_run
use std::fs::{File, OpenOptions};

use tagpatch::mkv;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut src = File::open("in.mkv")?;

    let mut edit = mkv::Edit::new();
    edit.tags.set("TITLE", ["Holiday 2026"]).clear("COMMENT");
    let plan = mkv::plan(&mut src, &edit, &mkv::Options::default())?;

    let mut out = OpenOptions::new().write(true).create_new(true).open("out.mkv")?;
    plan.write_to(&mut src, &mut out)?;
    out.sync_all()?;
    Ok(())
}
```

`examples/retag.rs` is a small command-line tool built the same way:

```sh
cargo run --example retag -- in.mp4 out.mp4 '©nam=Holiday 2026' '©cmt='
```

## Editing in place

Both writers leave padding behind the metadata they rebuild. Once a file has
been padded, later edits fit and every source range keeps its offset:

```text
source  | Src            | old tags | Src                     |
output  | Src            | Bytes    | Src                     |
          ^ same offsets              ^ same offsets
```

Such a plan is *in place*: the output is the source with a few ranges
overwritten (`Plan::patches`), so a multi-gigabyte video is retagged by
writing a few kilobytes. `Plan::patch_in_place` applies it to a file, writing
only the 4 KiB windows that change, so on a copy-on-write filesystem a
reflinked copy keeps sharing every untouched block with the original. Plans that move data are
streamed with `Plan::write_to` instead.

## Guarantees

* **No re-muxing**: media data is copied, never decoded. Positions that point
  into moved data (MP4 chunk offsets, Matroska SeekHead and Cues) are updated.
* **No panics on any input**: every index and size computation on file data
  is checked, enforced by Clippy lints and tested with hostile files.
* **Bounded memory**: only metadata is read into memory, up to a configurable
  limit, and allocations sized by the file are fallible.
* **No `unsafe` code.**
* **Refuse rather than guess**: damaged files and layouts that cannot be
  edited safely are reported as errors, not rewritten on a best-effort basis.

Reading MP4 tags is out of scope (use a tag library such as `mp4ameta`);
Matroska tags and attachments can be read with the `mkv` module.

## Minimum supported Rust version

Rust 1.88.

## License

[The Unlicense](https://unlicense.org).
