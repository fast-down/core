# flake.nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      fhs = pkgs.buildFHSEnv {
        name = "fhs-shell";
        # TLS comes from rustls + aws-lc-rs. Locked aws-lc-sys 0.45 builds its
        # bundled C/assembly sources with CcBuilder (prebuilt-nasm), so only a
        # C compiler is required; cmake and pkg-config are kept in case the
        # build path switches to CMake or probes system libraries on Unix.
        targetPkgs = pkgs: with pkgs; [
          gcc
          glibc
          glibc.dev
          cmake
          pkg-config
          # Rust is installed and pinned by rustup, not by nixpkgs: the pinned
          # nixpkgs (flake.lock, 2025-08) predates the workspace MSRV 1.91, so
          # nixpkgs' rustc would be too old. Inside the shell run
          # `rustup default 1.91.0` (or use `cargo +1.91.0`).
          rustup
        ];
      };
    in
      {
        devShells.${system}.default = fhs.env;
      };
}
