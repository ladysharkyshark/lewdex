{
  description = "Local Rust development shell";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
    in
    {
      devShells.${system}.default = pkgs.mkShell {
        # Tools needed at build/compile time (compilers, pkg-config, CLI helpers)
        nativeBuildInputs = with pkgs; [
          rustc
          cargo
          rust-analyzer
          clippy
          rustfmt
          pkg-config
        ];

        packages = with pkgs; [
          tokei
          ripgrep
          eza
          mediainfo
          bacon
          repomix
          cargo-audit
        ];

        # C/system libraries linked by crates (e.g., OpenSSL, SDL2, etc.)
        buildInputs = with pkgs; [
          # openssl
        ];

        # Optional environment setup when entering the shell
        shellHook = "";
      };
    };
}
