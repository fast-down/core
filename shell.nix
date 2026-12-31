{ pkgs ? import <nixpkgs> {} }:

pkgs.mkShell {
  # rustls + aws-lc-rs: locked aws-lc-sys 0.45 uses CcBuilder (prebuilt-nasm)
  # and only needs a C compiler. cmake and pkg-config are kept in case the
  # build path switches to CMake or probes system libraries on Unix.
  nativeBuildInputs = with pkgs; [
    cmake
    pkg-config
    # Rust is installed and pinned by rustup, not by nixpkgs: the pinned
    # nixpkgs (2025-08, older than the workspace MSRV 1.91) ships an older
    # rustc. Inside the shell run `rustup default 1.91.0` (or `cargo +1.91.0`).
    rustup
  ];
  buildInputs = with pkgs; [
    gcc
    glibc.dev
  ];
}
