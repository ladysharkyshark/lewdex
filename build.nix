# The pornvault server binary, built with the same Rust release as the
# default dev shell. `nix build` (or `nix build .#pornvault`).
# The binary is wrapped so FFMPEG and FFPROBE default to a pinned
# ffmpeg-headless (it has the libwebp encoders thumbnails need); setting either
# variable still overrides it.
#
# Tests don't run here (doCheck = false): CI already runs the whole workspace
# suite in the dev shell, and repeating it would double every image build.
{
  lib,
  makeRustPlatform,
  makeWrapper,
  ffmpeg-headless,
  toolchain,
}:
let
  rustPlatform = makeRustPlatform {
    cargo = toolchain;
    rustc = toolchain;
  };
  manifest = lib.importTOML ./Cargo.toml;
in
rustPlatform.buildRustPackage {
  pname = manifest.package.name;
  inherit (manifest.package) version;

  # Only what cargo reads, so editing docs, CI or the flake doesn't rebuild.
  # README.md is in because the settings help page include_str!s it.
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./README.md
      ./src
      ./crates
      ./static
    ];
  };

  cargoLock.lockFile = ./Cargo.lock;
  cargoBuildFlags = [
    "--package"
    "pornvault"
  ];
  doCheck = false;

  nativeBuildInputs = [ makeWrapper ];
  postInstall = ''
    wrapProgram $out/bin/pornvault \
      --set-default FFMPEG ${lib.getExe' ffmpeg-headless "ffmpeg"} \
      --set-default FFPROBE ${lib.getExe' ffmpeg-headless "ffprobe"}
  '';

  meta = {
    description = "Self-hosted media library server";
    license = lib.licenses.unlicense;
    mainProgram = "pornvault";
  };
}
