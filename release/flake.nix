{
  description = "Pinned release build environment for nix-moat";

  # The release baseline is intentionally an older supported Nixpkgs stable
  # branch (nixos-26.05: glibc 2.42, libgcc 15.3.0) rather than the development
  # flake's nixpkgs-unstable (27.05pre-git: glibc 2.44, libgcc 16.2.0).
  # release/flake.lock pins the exact Nixpkgs and rust-overlay revisions, so
  # dev/flake.lock updates never move the release baseline. rust-overlay
  # follows this Nixpkgs pin and provides the shared stable Rust 1.100.1
  # toolchain from lib/build-plan.nix. See release/README.md.
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-26.05";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };
      moat = import ../lib { src = ../.; };
      archive = moat.mkReleaseArchive {
        inherit pkgs;
        rustOverlay = rust-overlay.overlays.default;
      };
    in
    {
      packages.${system} = {
        archive = archive;
        releaseArchive = archive;
        default = archive;
      };
      lib.sourceFingerprint = moat.sourceFingerprint;
      lib.fingerprintSource = moat.fingerprintSource;
      lib.releaseBaseline = {
        target = system;
        nixpkgsBranch = "nixos-26.05";
        nixpkgsRevision = nixpkgs.rev or null;
        nixpkgsVersion = pkgs.lib.version;
        rustVersion = moat.rustVersion;
        glibcVersion = pkgs.glibc.version;
        libgccVersion = pkgs.libgcc.version;
        runtimeSonames = [
          "libc.so.6"
          "libgcc_s.so.1"
        ];
        archiveFileName = moat.releaseArchiveFileName;
      };
    };
}
