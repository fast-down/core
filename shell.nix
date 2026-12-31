{ pkgs ? import <nixpkgs> {} }:

pkgs.mkShell {
  # rustls + aws-lc-rs: locked aws-lc-sys 0.45 uses CcBuilder (prebuilt-nasm)
  # and only needs a C compiler. cmake and pkg-config are kept in case the
  # build path switches to CMake or probes system libraries on Unix.
  nativeBuildInputs = with pkgs; [
    cmake
    pkg-config
  ];
  buildInputs = with pkgs; [
    gcc
    glibc.dev
  ];
}
