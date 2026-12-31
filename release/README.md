# Release build environment

`release/flake.nix` defines the pinned x86_64-linux release baseline. It is separate from `dev/flake.nix`; `release/flake.lock` pins its inputs so development Nixpkgs updates do not move the release runtime baseline.

## Baseline

- Nixpkgs `nixos-26.05`, locked in `release/flake.lock` at revision `2709090f5307336e6701fbf51eec560a40a57d48` (`26.05pre-git`, glibc `2.42`, libgcc `15.3.0`). This is the older supported stable branch relative to the development flake's `nixpkgs-unstable` (`27.05pre-git`, glibc `2.44`, libgcc `16.2.0`), so released binaries can run on current stable and newer consumer Nixpkgs runtimes.
- `rust-overlay`, locked in `release/flake.lock` at revision `a1f0647af3cee99ebb5588c72b326ec46437bd9f` with `inputs.nixpkgs.follows = "nixpkgs"`, providing stable Rust `1.100.1` from the shared `rustVersion` in `lib/build-plan.nix`. Rust `1.100.1` supports the workspace's Rust 2024 edition and `Cargo.lock` version 4.

Moving the baseline is a deliberate release-infrastructure change.

## Entry points

- `nix build ./release#archive` (also `packages.x86_64-linux.releaseArchive` and `packages.x86_64-linux.default`) builds the deterministic archive `nix-moat-<version>-x86_64-linux.tar.gz` through the release baseline.
- `nix eval --json ./release#lib.releaseBaseline` reports the pinned baseline metadata (`nixpkgsRevision`, `rustVersion`, `glibcVersion`, `libgccVersion`, `runtimeSonames`, `archiveFileName`, and related fields).

The archive layout is:

```text
bin/moat
bin/moat-ctl
bin/moat-launcher
bin/moat-server
```

The four executables are dynamically linked against the release glibc and libgcc, and the archive bundles no shared libraries. Ordering, ownership, timestamps, and gzip metadata are normalized for deterministic rebuilds. The archive build uses the same `mkCompiledBinaries` definition in `lib/binary-source.nix` as local compilation.
