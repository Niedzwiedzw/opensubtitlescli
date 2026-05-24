{
  description = "A devShell example";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay.url = "github:oxalica/rust-overlay";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = {
    nixpkgs,
    rust-overlay,
    flake-utils,
    ...
  }:
    flake-utils.lib.eachDefaultSystem (
      system: let
        overlays = [(import rust-overlay)];
        pkgs = import nixpkgs {
          inherit system overlays;
        };
        rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        muslCC = pkgs.pkgsCross.musl64.stdenv.cc;
        buildInputs = with pkgs; [
          openssl
          pkg-config
          rustToolchain
          mpv
          ffmpeg
          muslCC
          geckodriver
        ];
        pkgConfigPath = pkgs.lib.makeSearchPathOutput "dev" "lib/pkgconfig" buildInputs;
        ldLibraryPath = pkgs.lib.makeLibraryPath buildInputs;
      in {
        devShells.default = with pkgs;
          mkShell {
            inherit buildInputs;
            # musl libc lacks __memcpy_chk and other _FORTIFY_SOURCE stubs,
            # so disable fortify hardening for the cross toolchain.
            hardeningDisable = ["fortify" "fortify3"];
            PKG_CONFIG_PATH = pkgConfigPath;
            LD_LIBRARY_PATH = ldLibraryPath;
            CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = "${muslCC}/bin/x86_64-unknown-linux-musl-gcc";
            CC_x86_64_unknown_linux_musl = "${muslCC}/bin/x86_64-unknown-linux-musl-gcc";
            AR_x86_64_unknown_linux_musl = "${muslCC}/bin/x86_64-unknown-linux-musl-ar";
          };
      }
    );
}
