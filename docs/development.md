# Development

## Setting up

The flake's dev shell has everything: the latest stable Rust (with
`rust-src`, `rust-analyzer` and `llvm-tools`), ffmpeg, mediainfo,
`cargo-insta`, `cargo-llvm-cov`, `cargo-audit`, and `bacon`. CI runs inside the
same shell, pinned by `flake.lock`, so what passes locally passes there.

```sh
nix develop               # latest stable, like CI
nix develop .#nightly     # nightly + cargo-fuzz, for fuzzing and branch coverage
```

Without Nix you need a current stable Rust and `ffmpeg`/`ffprobe` on `PATH`.

Run the server against a scratch library:

```sh
mkdir -p media/films && printf 'type = "pro"\nname = "Films"\nicon = "movie"\n' > media/films/section.toml
cargo run          # http://127.0.0.1:3000, first-admin link in the log
```

`./media`, `./cache` and `./state` are the defaults; all three are
git-ignored. Set `NEW_SECTION_VISIBILITY=guests` to skip opening sections by
hand.

## Rules for code

* [`CLAUDE.md`](../CLAUDE.md) has the code reuse rules: reuse what exists,
  don't abstract before the third use, no one- or two-line wrappers.
* Lints are strict and live in the workspace `Cargo.toml`
  (`[workspace.lints]`). Use `#[expect(…, reason = "…")]`, not `#[allow]`
  (`allow_attributes` warns). Keep `cargo clippy --workspace --all-targets`
  clean.
* `#![forbid(unsafe_code)]` in the app; the crates have no `unsafe` either.
* Every module starts with `//!` docs saying what it is for and how it fits.
  Those are the detailed documentation; these pages only give the overview.
  Intra-doc links must resolve: CI runs `cargo doc` with `-D warnings`.
* Every setting is read in [`src/settings.rs`](../src/settings.rs) and
  documented in a README table (a test checks the two match; see #192).
* Nothing logs client addresses, or who rated, logged or watched what.
* On-disk formats: bump the `vaultfile::Store` version rather than writing a
  migration (see [Storage](storage.md#changing-a-format)).
* UI: server-rendered maud, Beer CSS first, see
  [UI conventions](ui-conventions.md).

## Tests

```sh
cargo test --workspace -q
```

| Kind | Where | Notes |
|---|---|---|
| Unit tests | Beside the code, `#[cfg(test)] mod tests` or `tests.rs` | Most logic is tested without a filesystem: the catalogue, search, recommendations, the pass engine |
| Route tests | [`src/route_tests`](../src/route_tests.rs) | The real router, through `vaulttest::Req`, against a temporary library of placeholder files |
| Snapshot tests | `insta`, in `src/search/snapshots/` and elsewhere | Review changes with `cargo insta review` |
| Property tests | `proptest`; failures are saved in `proptest-regressions/` | Commit new regression files |
| End-to-end media tests | Tests that call `testutil::have_ffmpeg()` | They make synthetic clips with ffmpeg |
| Format tests | `crates/vaultfile/tests/format.rs`, `crates/tagpatch`, `crates/testmedia` | `testmedia` builds MP4 boxes and Matroska elements independently of `tagpatch`, so no writer is checked by its own reader |

Time is a trait (`Clock`, `Ticker`) everywhere it matters, so tests move it by
hand instead of sleeping.

**ffmpeg in tests.** Without ffmpeg, the tests that need it skip themselves,
unless `LEWDEX_REQUIRE_FFMPEG` is set: then they fail. The dev shell and CI set
it, so a broken ffmpeg can't let CI pass silently.

**Coverage:** `cargo llvm-cov --workspace --summary-only` (add `--branch` in
the nightly shell).

## Fuzzing

```sh
nix develop .#nightly -c cargo fuzz run tagpatch_mp4
```

| Target | What it feeds |
|---|---|
| `tagpatch_mp4`, `tagpatch_mkv` | Arbitrary bytes to every reader and to planning an edit: errors are fine, panics and plans that reach outside the file are not |
| `vaultfile_decode` | Arbitrary bytes to the snapshot and log decoders |
| `vaultfile_damage` | Arbitrary entries written as a log and a snapshot, then damaged: a damaged log keeps exactly the frames before the damage, a damaged snapshot is refused |

## Benchmarks

```sh
cargo bench -p mediasig    # whole-pipeline throughput and per-stage timings
cargo bench -p vaultfile   # encode and decode a library-sized store
```

They are there to catch regressions: run them on `main` and on your branch and
compare. CI only checks that they compile.

## CI

[`.github/workflows/ci.yml`](../.github/workflows/ci.yml), on every pull
request and every push to `main`, all inside `nix develop`:

```mermaid
flowchart LR
    pr["Pull request /<br/>push to main"] --> test["Test<br/>cargo test --workspace<br/>+ benches compile"]
    pr --> docs["Docs<br/>cargo doc, -D warnings"]
    pr --> audit["Advisories<br/>cargo audit"]
    pr --> cov["Coverage report<br/>(never fails the run)"]
```

`cargo audit` fails on any RustSec vulnerability; advisories that are
deliberately accepted are listed, with reasons, in `.cargo/audit.toml`.
Only Linux x86_64 is tested.

## Building and releasing

`nix build` builds the server from [`build.nix`](../build.nix), with the same
stable Rust as the dev shell but its minimal profile, and wraps it with a
headless ffmpeg. `nix build .#image` builds a container image
(`docker load < result`).

[`build.rs`](../build.rs) bakes the commit into the binary as
`LEWDEX_COMMIT` for the page footer (from git, or from the flake in the Nix
sandbox, which has no `.git`). The footer links to the commit, or, in a
release build (`LEWDEX_RELEASE`), to the release tag.

To release:

```mermaid
flowchart LR
    bump["Bump version<br/>in Cargo.toml"] --> merge["Merge to main<br/>(CI green)"]
    merge --> release["Publish a GitHub release<br/>tagged vX.Y.Z"]
    release --> wf["release.yml:<br/>tag = Cargo version?"]
    wf --> build["nix build .#release-image"]
    build --> push["Push to ghcr.io/ladysharkyshark/lewdex<br/>:X.Y.Z, and :latest<br/>unless a pre-release"]
```

[`release.yml`](../.github/workflows/release.yml) is the only thing that
publishes images. It doesn't run the tests again: the tagged commit is
expected to have passed CI on `main`.
