{
  description = "pornvault server and development shells";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };

      # Same components on both channels: rust-src for rust-analyzer,
      # llvm-tools for cargo-llvm-cov (it must match rustc's LLVM).
      extensions = [
        "rust-src"
        "rust-analyzer"
        "llvm-tools-preview"
      ];
      stable = pkgs.rust-bin.stable.latest.default.override { inherit extensions; };
      nightly = pkgs.rust-bin.selectLatestNightlyWith (
        toolchain: toolchain.default.override { inherit extensions; }
      );

      mkDevShell =
        toolchain: extra:
        pkgs.mkShell {
          # Toolchain (rustc, cargo, clippy, rustfmt, rust-analyzer) and build helpers.
          nativeBuildInputs = [
            toolchain
            pkgs.pkg-config
          ];

          packages =
            with pkgs;
            [
              # Runtime + tests: video/AVIF thumbnails and synthetic test clips.
              ffmpeg
              mediainfo

              # Cargo subcommands used by the project.
              cargo-llvm-cov # CI coverage job
              cargo-insta # insta snapshot review
              cargo-audit # RustSec advisories

              # General helpers.
              bacon
              tokei
              ripgrep
              eza
              repomix
            ]
            ++ extra;

          # ffmpeg is on PATH here, so tests that need it fail instead of
          # skipping (same as CI; see src/testutil.rs).
          PORNVAULT_REQUIRE_FFMPEG = "1";
        };
    in
    {
      devShells.${system} = {
        # `nix develop` (or direnv): latest stable, like CI.
        default = mkDevShell stable [ ];

        # `nix develop .#nightly`: fuzzing (fuzz/, `cargo fuzz run <target>`) and
        # `cargo llvm-cov --branch`.
        nightly = mkDevShell nightly [ pkgs.cargo-fuzz ];
      };

      # `nix build` / `nix run`: the server, see build.nix. Same stable release
      # as the dev shell, but the minimal profile: with rust-src installed,
      # rustc writes std's source paths into panic messages and the binary
      # would keep the whole 2 GiB toolchain alive.
      packages.${system} = rec {
        pornvault = pkgs.callPackage ./build.nix { toolchain = pkgs.rust-bin.stable.latest.minimal; };
        default = pornvault;

        # `nix build .#image`: a container image tarball (`docker load < result`).
        # The release workflow pushes it to ghcr.io; see README "Docker".
        image = pkgs.dockerTools.buildLayeredImage {
          name = "ghcr.io/ladysharkyshark/pornvault";
          tag = pornvault.version;
          # Mount points, owned by the default user, and a /tmp for tempfile.
          fakeRootCommands = ''
            mkdir -p media cache state tmp
            chown 1000:1000 media cache state
            chmod 1777 tmp
          '';
          config = {
            # `docker run IMAGE create-admin aya` replaces only the command.
            Entrypoint = [ (pkgs.lib.getExe pornvault) ];
            Cmd = [ "serve" ];
            User = "1000:1000";
            Env = [
              "BIND=0.0.0.0:3000"
              "MEDIA_ROOT=/media"
              "CACHE_DIR=/cache"
              "STATE_DIR=/state"
            ];
            ExposedPorts."3000/tcp" = { };
            Labels = {
              "org.opencontainers.image.source" = "https://github.com/ladysharkyshark/pornvault";
              "org.opencontainers.image.version" = pornvault.version;
              "org.opencontainers.image.revision" = self.rev or "dirty";
              "org.opencontainers.image.licenses" = "Unlicense";
            };
          };
        };
      };

      formatter.${system} = pkgs.nixfmt;
    };
}
