# Recommendations

[`src/recommend`](../src/recommend/mod.rs) answers two questions: which files
are like this one (**More like this**, on every item page) and what this user
might want next (**For you**, the home page). Both are content-based only:
files are compared by what they say and how they look and sound, never by
what other users did. No machine learning is involved, and nothing leaves the
server.

## One score per pair of files

Every pair of files gets one score, blended from each similarity **family**
both files have ([`blend.rs`](../src/recommend/blend.rs)):

```mermaid
flowchart LR
    subgraph files["Two files"]
        a["File A"]
        b["File B"]
    end
    a & b --> meta["Metadata<br/>TF-IDF cosine"]
    a & b --> vis["Visual<br/>mediasig"]
    a & b --> cont["Container<br/>mediasig"]
    a & b --> aud["Audio<br/>mediasig"]
    meta -- "0.6" --> blend(("weighted<br/>blend"))
    vis -- "0.25 × 4/5" --> blend
    cont -- "0.25 × 1/5" --> blend
    aud -- "0.15" --> blend
    blend --> score["Score"]
```

The weights are `REC_FAMILY_WEIGHTS`. A family either side lacks is left out
and the others are scaled up to fill its share: a photo has no audio, and a
file the similarity pass hasn't reached yet still ranks on its metadata.

### The metadata family

[`metadata.rs`](../src/recommend/metadata.rs): one sparse TF-IDF vector per
file. Its features are the file's tags, performers, every level of its studio
and collection chains, and the words of its title and description, each
folded with `TextFold` so case and accents don't split them. A feature is its
field plus its folded text, weighted by `REC_FIELD_WEIGHTS` and by how rare it
is in the library. Two files compare by the cosine of their vectors.

### mediasig

[`crates/mediasig`](../crates/mediasig/README.md) turns sampled frames,
audio and a few container numbers into a 160-byte signature:

| Family | Bytes | From | What it describes |
|---|---|---|---|
| Visual | 115 | 64×40 RGB frames | Colour histogram, colour layout, edge orientations and density, brightness, contrast, saturation |
| Container | 6 | Geometry and packet sizes | Aspect, orientation, duration, frame rate, motion and cut proxies |
| Audio | 38 | 16 kHz mono samples | MFCCs, spectral shape, loudness, silence, onset rate |

The last byte says which families are present. Signatures are compared by a
weighted cosine over values standardised across the library, so a value that
barely varies in this library counts for little.

The crate is pure data processing: it opens no files and runs no decoders.
[`similarity/extract.rs`](../src/similarity/extract.rs) feeds it from ffmpeg,
decoding each file once:

```mermaid
flowchart LR
    file[("Video")] --> probe["ffprobe<br/>streams, duration,<br/>geometry, packets"]
    file --> ff["ffmpeg (one decode)"]
    ff -- "keyframes, ~1 per 20 s<br/>(32 to 128), 64×40 rgb24" --> vx["VisualExtractor"]
    ff -- "audio, 16 kHz mono f32,<br/>streamed" --> ax["AudioExtractor"]
    probe --> cx["ContainerStats"]
    vx & ax & cx --> sig["Signature (160 B)"]
    sig --> store[("features.log<br/>by content ID")]
```

Photos get one frame and no audio. Signatures are keyed by content ID, so a
renamed or retagged file keeps its signature. The pass that runs this is
described in [Background work](background-work.md#the-pass-engine).

## More like this

The `Recommender` follows the catalogue's change feed, like search does. For
an item page it ranks every other file of the same kind, in a section the
viewer may see, by its blended score against this file
([`ranker.rs`](../src/recommend/ranker.rs)), leaving out the file itself and
any copy of it (same content ID). It shows 24; when fewer than 24 match, the
rest are the files after this one in its own folder. Results are cached per
file until the library, the content IDs or the signatures change.

## For you

[`foryou.rs`](../src/recommend/foryou.rs) builds each user's taste as a
profile per kind (videos and photos separately) from their own signals:

| Signal | Weight (setting) |
|---|---|
| Logged ("I came") | +3 per entry (`REC_W_LOG`) |
| Liked | +1 (`REC_W_LIKE`) |
| Watched to the end | +0.5 (`REC_W_WATCHED`) |
| Disliked | −1.5 (`REC_W_DISLIKE`) |

Each signal fades with age (half its weight after `REC_HALF_LIFE_DAYS`, 120).

```mermaid
flowchart TD
    signals["Likes, dislikes, log,<br/>watch history (this user)"] --> profile["Taste profile<br/>(per kind, faded by age)"]
    profile --> scoreall["Score every visible file<br/>of that kind (same blend)"]
    scoreall --> drop["Drop disliked files"]
    drop --> push["Push down (× 0.5) recent<br/>logs, likes and watched"]
    push --> explore["Every 5th slot: a recent addition<br/>above the median score,<br/>not yet voted, logged or watched<br/>(seeded per user per day)"]
    explore --> cap["At most 3 per performer<br/>or top-level studio per 24"]
    cap --> list["The user's list"]
```

Users with no signals of a kind, and guests, get that kind's newest additions
instead. A profile is built in memory for one ranking and dropped; nothing
here stores, logs or prints a signal.

A user's list is cached for 10 minutes, or until they vote or log something,
or the library changes. The home page shows the first 24 of each kind;
`/for-you/videos` and `/for-you/photos` scroll through the rest with a cursor
that names the list it came from, so a page that scrolls past a rebuilt list
offers to start over instead of repeating or skipping cards.

## Tuning

`REC_DEBUG=on` shows admins, under every More like this and For you card, its
score, its similarity in each family, any push-down, and what it shares most
([`explain.rs`](../src/recommend/explain.rs)). Reasons are worked out for the
cards on the page when asked for, never stored, and a For you reason only
reaches the user it was built for. Every weight is a setting (see the
[README](../README.md#recommendations-1)).
