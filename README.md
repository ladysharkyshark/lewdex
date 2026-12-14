# MediaVault

A small Rust (axum + maud) site for serving a media library you manage yourself.
No uploads, no database: **the folder layout is the catalogue**.

```
media/
  pro/<Studio>/<Sub-studio>/.../<file>     studios nest to any depth
  amateur/<Person>/<file>                  one folder per person
```

Photos (`jpg jpeg png webp gif avif bmp`) and videos
(`mp4 m4v webm mkv mov avi wmv mpg mpeg`) are picked up automatically; other
files and anything starting with `.` are ignored and never served. Folders with
no media are hidden.

## Run

Needs `ffmpeg` and `ffprobe` on `PATH` for video thumbnails.

```sh
cargo run --release
# → http://127.0.0.1:3000
```

| Variable     | Default          | Meaning                                  |
|--------------|------------------|------------------------------------------|
| `MEDIA_ROOT` | `./media`        | Library root (`pro/` and `amateur/` are created if missing) |
| `CACHE_DIR`  | `./cache`        | Thumbnails live in `<CACHE_DIR>/thumbs`  |
| `BIND`       | `127.0.0.1:3000` | Listen address                           |
| `EMBEDDED_THUMBS` | `1`         | Use cover art embedded in videos as the thumbnail; `0`/`false`/`no`/`off` always generates a frame |

Logging uses `RUST_LOG` (default: `mediavault=info`). For detailed diagnostics,
run `RUST_LOG=mediavault=debug cargo run`; use `mediavault=trace` for cache hits,
or `mediavault=warn` for warnings and errors only. You can add crate-specific
directives, e.g. `RUST_LOG=mediavault=debug,tower_http=warn`.
Debug logs may include local media paths and filenames; keep logs private.

It binds to localhost by default. There is **no authentication yet**; put it
behind a reverse proxy with auth before exposing it.

## Routes

| Path                       | What it does                                              |
|----------------------------|-----------------------------------------------------------|
| `/`                        | Section picker                                            |
| `/pro`, `/pro/<studio>/…`  | Studio / sub-studio browser + content grid                |
| `/amateur`, `/amateur/<person>` | People grid, then a person's photos and videos (`?kind=video\|photo` filters) |
| `/view/<path>`             | Player / image viewer, download button, prev/next         |
| `/file/<path>`             | Inline file (HTTP Range, so video seeks)                  |
| `/download/<path>`         | Same file with `Content-Disposition: attachment`          |
| `/thumb/<path>`            | 480px JPEG thumbnail, generated on first request and cached |

## Notes

- Thumbnails: photos via the `image` crate (EXIF rotation honoured). Videos use,
  in order: the cover image embedded in the file (MP4/MOV cover art, MKV cover
  attachment; disable with `EMBEDDED_THUMBS=0`), else a frame from the middle of
  the video (duration from `ffprobe`), else the first frame. The cache key
  includes mtime and size, so replacing a file refreshes its thumbnail.
- Path handling: every segment is validated (no empty, dot-prefixed, `\` or NUL
  segments) and only files under `pro/` or `amateur/` with a known extension are
  served. Symlinks inside the library are followed deliberately.
- The library is re-read on every request, so new files appear immediately.

## Not in the MVP

Pagination for very large folders, search, auth/age gate, caching of directory
scans, and a retry-limit for thumbnails that fail to generate.
