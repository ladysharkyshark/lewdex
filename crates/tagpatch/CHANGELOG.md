# Changelog

All notable changes to this crate are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the crate
follows [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Changed

- `mp4`: when growing `moov` pushes media data past 4 GiB, `stco` chunk offset
  tables are rewritten as `co64` instead of the edit being refused.
- `Plan::write_to` returns `tagpatch::Result`. A source whose length no longer
  matches the plan is the new `Error::SourceChanged { actual, planned }`
  instead of an `io::Error` of kind `Other`.

## [0.1.0]

Initial version.

### Added

- `mp4`: plan edits of the iTunes-style item list (`moov/udta/meta/ilst`),
  keeping `free` padding behind it and updating chunk offsets when `moov` grows.
- `mkv`: plan edits of global `Tags`, `Attachments` and the Segment `Title`,
  keeping `Void` padding behind rebuilt elements and updating SeekHead and Cues
  positions when Clusters move. Readers for tags and attachments.
- `Plan`: the output as literal bytes and source ranges, executed by streaming
  (`Plan::write_to`) or, for in-place plans, by patching (`Plan::patches`).
- Limits on memory use and list lengths for untrusted input; the library never
  panics on file contents.
