# JSON API

`/api/v1` is for frontends other than the built-in pages: a desktop or phone
app, a TV, a script, or a web app on another origin. It gives the same lists
as the pages, to the same people ([`src/api.rs`](../src/api.rs)).

```sh
curl -H "Authorization: Bearer $TOKEN" https://lewdex.example/api/v1/me
```

Within `v1`, routes and fields are only added, so ignore fields you don't
know. Editing metadata, the trash and background tasks aren't part of it: the
other `/api/…` routes belong to the pages and may change.

## Logging in

The user makes an **app token** on their account page and pastes it into the
app. Send it with every request, media included, as
`Authorization: Bearer <token>`. It acts as its user. A token that is wrong,
expired or revoked is a 401 on every route, so ask for a new one then.

Web apps can call the API from any origin: responses to requests with a token
carry CORS headers. Cookies are never used across origins.

## Conventions

* A **path** (`films/Studio/clip.mp4`) names a file or folder. In a URL,
  percent-encode each segment and keep the slashes.
* **URLs** in answers (`file`, `thumb`, `preview`, `signed_file`) are
  relative to the server and already encoded.
* **Times** are RFC 3339 in UTC. Durations and positions are seconds.
* **Lists** are `{ "items": […], "next": "…" | null }`. For the next page,
  repeat the request with `after=<next>`. Treat `next` as opaque, and send
  the same other parameters with it. `null` is the end.
* **Errors** are `{ "error": "message", "field": null }` with a matching
  status: 400 for a bad parameter or `after`, 401 for the token, 404 for
  anything that doesn't exist or that the user may not see, 429 with
  `Retry-After` for a guest over the limit, 503 to try again. A malformed
  request body is a 4xx with a plain text message.

## Reading

| `GET /api/v1/…` | Parameters | Answer |
|---|---|---|
| `me` | | The user, their playback preferences, and the sections to browse |
| `count` | | How many videos and photos there are, in all the sections the user may see: `{ "total": 1234 }` |
| `for-you` | `kind=video` (default) or `photo` | A list of items, and `personal` and `restarted` |
| `browse/{path}` | `sort`, `dir`, `folders`, `kind` | A list of a section's or folder's items and folders |
| `search` | `q`, `sort`, `dir`, `kind`, `from`, `to`, `tag`, `performer`, `studio`, `collection`, `min_duration`, `max_duration`, `min_height`, `added_since` | A list of items, and `total` |
| `facets` | `field=tag`, `performer`, `studio` or `collection`; `prefix`, and any of `search`'s | Up to 20 values: `{ "values": [{ "value", "count" }] }` |
| `performers` | | Every performer, most files first, in the same shape |
| `items/{path}` | | One file in full |
| `by-id/{id}` | | The same, for the file with this content ID |
| `liked` | | A list of the items the user likes |
| `history` | | A list of what the user watched |
| `log` | | A list of the user's orgasm log |

* `sort` is `name`, `filename`, `added`, `released` or `size`, and for
  `search` also `duration` and `relevance` (its default). `dir` is `asc` or
  `desc`. `folders` is `first`, `last` or `mixed`. `kind` is `video` or
  `photo`.
* `from` and `to` are release dates: `YYYY`, `YYYY-MM` or `YYYY-MM-DD`.
  `tag`, `performer`, `studio` and `collection` can be repeated.
* `min_duration` and `max_duration` are seconds. `min_height` is pixels, and
  compared with the shorter side, so 1080 finds 1080x1920 too. A file whose
  duration or size in pixels isn't known (yet) doesn't match these, and sorts
  last by `duration`. Photos have no duration.
* `added_since` finds files added then or later. It is an RFC 3339 time, or
  `YYYY-MM-DD` for midnight UTC. Percent-encode it: a bare `+` in a query
  string means a space.
* A `search` with neither `q` nor a filter finds nothing.
* A performer's page is `search?performer=<name>&sort=released`, a studio's
  `search?studio=<name>`.
* `restarted: true` in `for-you` means the ranking changed since the last
  page and this is the first page of the new one: replace what you have.
* `liked`, `history` and `log` need an account (404 for guests), and for now
  come whole, with `next` always `null`.

### Items

Every list has the same item:

```json
{
  "type": "video",
  "path": "films/Studio/clip.mp4",
  "id": "0f3c…",
  "title": "Clip",
  "performers": ["Jane Doe"],
  "studios": ["Studio"],
  "released": "2025-06",
  "added": "2026-12-20T06:00:00Z",
  "size": 734003200,
  "width": 1920,
  "height": 1080,
  "duration": 1325.4,
  "watched": false,
  "position": 312.5,
  "file": "/file/films/Studio/clip.mp4",
  "thumb": "/thumb/films/Studio/clip.mp4",
  "preview": "/preview/films/Studio/clip.mp4"
}
```

`type` is `video` or `photo`. `id` is the file's content, so it stays the
same when the file is moved, renamed or retagged; a re-encoded or remuxed file
is a new one. Save it to refer to a file, and find the file again with
`by-id/{id}`: how a file's content becomes its ID won't change. Copies of a
file have the same ID today. What should happen to them is undecided, so don't
rely on that, or on which copy an ID finds.

`id` is `null` until the server has read a new file, as are the values that
come from its metadata. `title` falls back to the file name. `position` is
where this user left off. `preview` is an animated WebP, for videos only.

`browse` also has folders:

```json
{ "type": "folder", "path": "films/Studio", "name": "Studio", "count": 42, "size": 9130000000, "thumb": "/thumb/films/Studio/clip.mp4" }
```

`history` and `log` wrap the item, `null` when the file is gone or no longer
the user's to see:

```json
{ "id": "0f3c…", "at": "2026-12-20T06:00:00Z", "at_ns": "1797746400000000000", "item": { } }
```

`items/{path}` is the item plus `description`, `tags`, `collections`,
`source` (a URL), `container`, `streams` (codecs, for choosing a player),
`rating`, `signed_file`, `related` (items like it) and `pending`, which is
`true` while the metadata hasn't been read yet.

## Playing

Give the player `file` and the `Authorization` header. It supports ranges.
Files are served as they are: nothing is transcoded.

For a player that can't send a header (a `<video>` element, casting), use
`signed_file`. It works without the token until `MEDIA_LINK_TTL` runs out,
for anyone who has it. The server treats whoever uses it as a guest, so it is
rate limited and paced; prefer `file` for everything else.

Start at `position` if `me` says `resume`. While playing, send `watch` every
few seconds; the server decides what counts as started and as watched, and
ignores it if the user's history is off.

## Writing

`POST` with a JSON body. All of these need an account.

| `POST /api/v1/…` | Body | Answer |
|---|---|---|
| `rating` | `{ "path" or "id", "vote": "like" \| "dislike" \| "none" }` | `{ "vote", "likes", "dislikes", "min_votes" }` |
| `watch` | `{ "path" or "id", "position", "duration" }` | 204 |
| `history/delete` | `{ "id" }` | 204 |
| `history/clear` | | 204 |
| `came` | `{ "path" }`: adds the file to the log, now | `{ "count" }` for that file |
| `came/delete` | `{ "id", "at" }`, `at` being the entry's `at_ns` | 204 |
| `came/clear` | | 204 |

`rating` and `watch` take the file's `path` or its content `id`, never both.

`likes` and `dislikes` are `null` until a file has `min_votes` votes, except
for admins.
