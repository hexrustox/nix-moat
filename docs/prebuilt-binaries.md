# Prebuilt binaries and local compilation

`nix-moat.lib.mkMoat` selects how it obtains the four nix-moat executables (`moat`, `moat-ctl`, `moat-launcher`, and `moat-server`) from one binary source: prebuilt by default, or locally compiled when `localCompile = true`. The host devshell and the **moat image** always use the same selected source.

The root nix-moat flake has no `rust-overlay` input, so consuming nix-moat with prebuilt binaries does not fetch a Rust overlay. Local compilation requires the consuming flake to provide its own `rust-overlay` input and pass its overlay explicitly.

## Prebuilt binaries by default

Call `mkMoat` with only `pkgs` (plus the options your project uses):

```nix
moat = nix-moat.lib.mkMoat {
  inherit pkgs;
  watchFiles = [ "flake.lock" ];
};
```

In this mode:

- `localCompile` defaults to `false` and `rustOverlay` is not required and is not evaluated, so an omitted, `null`, or even throwing overlay expression cannot break a prebuilt build.
- The four executables come from the **release archive** selected by the checked-in **release manifest** at `release/manifest.json`.
- Host packages, wrappers, and the **moat image** all use the same prebuilt binaries and normal package metadata (`name`, `meta.mainProgram`, and `meta.description`) is preserved.
- The archive is fetched as a fixed-output derivation pinned by the manifest SHA-256 SRI hash.

Prebuilt binaries are published only for `x86_64-linux` and are dynamically linked against glibc and libgcc. They are not static binaries and the archive does not bundle shared libraries. See [Runtime-library boundary](#runtime-library-boundary) for the consumer requirements.

## Local compilation

Opt into local compilation explicitly:

```nix
inputs.rust-overlay = {
  url = "github:oxalica/rust-overlay";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

```nix
moat = nix-moat.lib.mkMoat {
  inherit pkgs;
  localCompile = true;
  rustOverlay = rust-overlay.overlays.default;
  watchFiles = [ "flake.lock" ];
};
```

- `localCompile = true` requires `rustOverlay`. Omitting it fails during evaluation with `nix-moat: cannot compile locally: missing required rustOverlay input for localCompile = true`.
- Local compilation builds from the nix-moat source in your flake input using your Nixpkgs and your Rust overlay. It does not read or validate the release manifest and does not apply the release baseline's runtime-library minimums.
- Use local compilation when you are changing Rust or Nix library source in a checkout, when you are not on `x86_64-linux`, when your Nixpkgs runtime libraries are older than the release baseline, or during the bootstrap period before a release manifest exists.

Because local compilation uses your Nixpkgs and Rust overlay, the compiled binaries link against your Nixpkgs glibc and libgcc and can be used with older or newer Nixpkgs pins that are otherwise valid for nix-moat's source.

## Runtime-library boundary

A **prebuilt binary** is dynamically linked against the **release baseline** runtime (currently `nixos-26.05`, with glibc `2.42` and libgcc `15.3.0`), which is pinned in `release/flake.lock` independently of the development Nixpkgs. Packaging does not run the raw archive: it unpacks each executable and rewrites its ELF interpreter to the consumer Nixpkgs's `pkgs.glibc` and its RPATH to the consumer Nixpkgs's `pkgs.glibc` and `pkgs.libgcc`. The resulting package closure depends on the consumer's runtime libraries, and the **moat image** closure includes those consumer libraries rather than the release build's libraries.

Before building a **prebuilt binary**, nix-moat verifies the consumer's runtime libraries against the requirements recorded in the release manifest:

- the consumer Nixpkgs must provide `glibc` and `libgcc`;
- each provided version must be equal to or newer than the manifest's `runtime.minimumVersions`;
- the manifest's required sonames must be known library requirements (`libc.so.6` and `ld-linux-x86-64.so.2` map to glibc; `libgcc_s.so.1` maps to libgcc);
- unknown required sonames or unknown minimum-version libraries are rejected rather than silently left unresolved.

A supported or newer consumer runtime (for example a current `nixpkgs-unstable` with glibc `2.44` and libgcc `16.2.0`) needs no Rust build and works normally. On a consumer Nixpkgs whose glibc or libgcc is missing or older than the manifest minimum, evaluation fails with an actionable `nix-moat:` error naming the library and version before any ELF loader error can occur at runtime. The error points to local compilation:

```text
nix-moat: cannot use prebuilt binaries: consumer Nixpkgs runtime library 'glibc' version '2.31' is older than the release manifest minimum '2.42'
nix-moat: hint: set localCompile = true and provide rustOverlay to compile locally
```

Set `localCompile = true` and provide your `rustOverlay` to recover. There is no automatic fallback to local compilation: the explicit opt-in keeps evaluation predictable and makes the need for a Rust toolchain visible.

The runtime-library check is lazy: it runs only when a prebuilt package is actually required. Local compilation and unrelated outputs (for example `mkMoat`'s `moatDevShell` fragment) do not evaluate the manifest or runtime requirements.

## Manifest and checkout validation

In prebuilt mode, nix-moat validates the **release manifest** at `release/manifest.json` only when prebuilt packages are required. It rejects, with local-compilation guidance:

- a missing manifest;
- an unsupported platform or manifest target other than `x86_64-linux`;
- a manifest version that does not match the checkout's `Cargo.toml` package version;
- a manifest URL that is not a GitHub release download URL for `v<version>` or `v<version>-beta.1` and the expected archive filename `nix-moat-<version>-x86_64-linux.tar.gz`;
- a malformed, non-canonical, or non-SRI `sha256`, missing runtime requirements, or an invalid manifest schema;
- a **source fingerprint** that does not match the checkout.

The **source fingerprint** is shared by Nix evaluation and release tooling (`lib/source-fingerprint.nix`) so a checkout cannot pass one and fail the other. It covers only runtime and library inputs:

- `Cargo.toml` and `Cargo.lock`;
- `src/**`;
- `lib/**`;
- `flake.nix` (the root flake API).

It intentionally excludes the release manifest, documentation, tests, smoke-test material, developer flake inputs, release tooling, and CI files. Editing those files does not invalidate a matching manifest; editing Rust runtime source, Nix library behavior, or the root flake API does, so changed library code cannot silently pair with stale prebuilt binaries. In that case either use the matching release or opt into local compilation.

The manifest itself has these fields:

```json
{
  "schemaVersion": 1,
  "version": "0.1.0",
  "target": "x86_64-linux",
  "url": "https://github.com/hexrustox/nix-moat/releases/download/v0.1.0/nix-moat-0.1.0-x86_64-linux.tar.gz",
  "sha256": "sha256-<base64>",
  "sourceFingerprint": "<64-character SHA-256 hex or SRI>",
  "runtime": {
    "minimumVersions": {
      "glibc": "2.42",
      "libgcc": "15.3.0"
    },
    "requiredSonames": [
      "libc.so.6",
      "libgcc_s.so.1"
    ]
  }
}
```

There is no channel field: the beta or stable channel is carried by the release tag in `url`. Beta and stable archives have the same filename, and stable promotion changes only `url`, preserving the tested bytes, `sha256`, `sourceFingerprint`, and runtime requirements. Until the stable release workflow finishes publishing that asset, the stable URL is not yet downloadable; the beta asset bytes and hash remain the tested source of truth.

## Bootstrap period and missing manifests

During the initial bootstrap period, before the first beta manifest is committed, `release/manifest.json` does not exist. Local compilation remains the supported path until that manifest exists. Prebuilt mode fails clearly instead of silently falling back:

```text
nix-moat: cannot select prebuilt binaries: release manifest 'release/manifest.json' is missing
nix-moat: hint: set localCompile = true and provide rustOverlay to compile locally
```

For this repository's own development, smoke-test, and end-to-end fixtures, the dev flake, smoke-test template, and e2e fixture all set `localCompile = true` and provide their own `rust-overlay`, so they do not depend on published release binaries. A consuming project in the bootstrap period does the same until it pins a nix-moat revision that contains a release manifest.

## Troubleshooting

| Symptom | Meaning | Recovery |
| --- | --- | --- |
| `release manifest 'release/manifest.json' is missing` | Bootstrap period, or checkout has no manifest | Use `localCompile = true` with `rustOverlay`, or pin a released nix-moat revision |
| Manifest version does not match `Cargo.toml` | Checkout and manifest are from different versions | Pin the matching release revision/tag, or use local compilation |
| Source fingerprint does not match | Runtime source, Nix library, or root flake API changed relative to the manifest | Use the matching release, or opt into local compilation |
| Unsupported platform | Prebuilt binaries exist only for `x86_64-linux` | Use `localCompile = true` with `rustOverlay` |
| Consumer glibc or libgcc missing or older | Consumer Nixpkgs is below the release baseline | Use `localCompile = true` with `rustOverlay` |
| Unknown required soname/library | Manifest names a runtime library packaging does not know how to satisfy | Update the manifest/tooling; local compilation avoids the prebuilt runtime boundary |

Maintainer release procedures are documented in [`release/README.md`](../release/README.md), and the rationale for these boundaries is recorded in [`docs/adr/0013-prebuilt-release-binaries.md`](adr/0013-prebuilt-release-binaries.md).
