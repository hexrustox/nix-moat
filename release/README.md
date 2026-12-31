# Release build environment

This is the maintainer guide for building, validating, and publishing nix-moat releases. Consumer behavior for prebuilt binaries, local compilation, and runtime-library requirements is documented in [`docs/prebuilt-binaries.md`](../docs/prebuilt-binaries.md); the architectural rationale is recorded in [`docs/adr/0013-prebuilt-release-binaries.md`](../docs/adr/0013-prebuilt-release-binaries.md).

`release/flake.nix` defines the pinned x86_64-linux release baseline. It is separate from `dev/flake.nix`; `release/flake.lock` pins its inputs so development Nixpkgs updates do not move the release runtime baseline.

## Baseline

- Nixpkgs `nixos-26.05`, locked in `release/flake.lock` at revision `2709090f5307336e6701fbf51eec560a40a57d48` (`26.05pre-git`, glibc `2.42`, libgcc `15.3.0`). This is the older supported stable branch relative to the development flake's `nixpkgs-unstable` (`27.05pre-git`, glibc `2.44`, libgcc `16.2.0`), so prebuilt binaries can run on current stable and newer consumer Nixpkgs runtimes.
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

## Release command

The release tooling lives in `release/command/` and builds as the `moat-release` Cargo binary (`cargo run --locked --bin moat-release -- ...`). Release tooling source is outside the runtime source fingerprint, so changing release tooling does not invalidate prebuilt binaries (`Cargo.toml` itself is fingerprinted because it is a runtime input). The binary exposes beta creation, stable promotion, shared release-tag validation, retry-safe archive publication, and stable publication from the tested beta asset as separate operations; the pre-push entry script routes release tags to the same validation command used by CI.

Release tags are immutable and follow one convention:

- Beta tag: `v<version>-beta.1`, where `<version>` is the `Cargo.toml` package version.
- Stable tag: `v<version>`.

There is one beta tag per version. A bad beta is replaced by bumping the Cargo package version and creating a new beta, never by moving or reusing a tag. The release manifest is written to `release/manifest.json` and has no channel field; the beta or stable channel is carried by the download URL (`https://github.com/hexrustox/nix-moat/releases/download/<tag>/<archive-file-name>`). The URL tag must be the manifest version's stable tag (`v<version>`) or beta tag (`v<version>-beta.1`). Stable promotion changes only that URL while preserving the hash, fingerprint, runtime requirements, and tested bytes.

The manifest schema is:

```json
{
  "schemaVersion": 1,
  "version": "0.1.0",
  "target": "x86_64-linux",
  "url": "https://github.com/hexrustox/nix-moat/releases/download/v0.1.0-beta.1/nix-moat-0.1.0-x86_64-linux.tar.gz",
  "sha256": "sha256-<base64>",
  "sourceFingerprint": "<64-character SHA-256 hex>",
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

`schemaVersion` is optional when reading and must be `1`; beta creation always writes it. `target` is optional when reading and defaults to `x86_64-linux`; beta creation always writes it. `sha256` must be a canonical 44-character base64 SRI SHA-256 hash of the 32-byte archive digest, `sourceFingerprint` accepts the 64-character SHA-256 hex digest (or its SRI form), and `runtime.minimumVersions` must include `glibc` and `libgcc` with a non-empty `runtime.requiredSonames` list. Packaging rejects unknown required sonames or unknown runtime-library names instead of leaving them unresolved.

The shared source fingerprint is computed by `lib/source-fingerprint.nix` and covers `Cargo.toml`, `Cargo.lock`, `flake.nix`, and all regular files under `src/` and `lib/`. It excludes `release/manifest.json`, release tooling, documentation, tests, smoke-test material, developer flake inputs, and CI files. The release command calls the same fingerprint implementation used by flake evaluation, so local validation and CI cannot disagree about whether a checkout matches the manifest. Evaluation uses the manifest to validate platform, version, URL/channel, archive filename, hash format, fingerprint, and consumer runtime libraries; maintainers should treat all of those fields as part of the release contract.

## Release procedure

A release is created and promoted locally, then pushed for CI publication:

1. Update `Cargo.toml` to the new version and commit all source changes.
2. Create the local beta with `moat-release beta v<version>-beta.1`. This writes and commits `release/manifest.json`, builds the archive through the pinned release environment, and creates the beta tag locally.
3. Push the beta commit and tag to the repository. This triggers the beta-tag workflow, which runs `task check`, shared tag validation, an archive rebuild, and retry-safe publication of the verified bytes as a draft prerelease turned public prerelease.
4. Once the beta release asset exists and has been accepted, create the local stable promotion with `moat-release promote v<version>`. Promotion downloads the beta asset through the release host boundary, verifies its bytes against the manifest hash, changes only the manifest URL to the stable tag, and creates the stable tag locally.
5. Push the stable manifest commit and stable tag. The stable-tag workflow verifies the shared rules, downloads the beta asset, and publishes those identical bytes to the stable release without rebuilding or running repository checks.

Release commands never push; pushing the manifest commits and tags is always a separate maintainer action. The pre-push hook validates any pushed tag ref through the shared validation command, and ordinary branch pushes still run `task check` with the release-archive-building tests skipped, so they do not rebuild a release archive while keeping the existing check behavior and cost.

### Create a local beta

```sh
cargo run --locked --bin moat-release -- beta v0.1.0-beta.1
```

Beta creation requires a clean worktree (no modified or untracked files), an `x86_64-linux` host, a Cargo package version matching the tag, and no existing release tag for that version. It writes `release/manifest.json` with the beta URL, archive SHA-256 SRI hash, shared source fingerprint, and baseline runtime requirements, commits only the manifest with `chore(release): add beta manifest for <tag>`, and creates the beta tag locally. It never pushes and never contacts the release host. Failure before the commit or tag leaves no commit or tag behind.

The archive is built through the pinned release environment (`./release#archive`). The source fingerprint is computed with `lib/source-fingerprint.nix`, shared with flake evaluation. Runtime minimum versions and required sonames come from `./release#lib.releaseBaseline`.

### Promote a beta to stable

```sh
cargo run --locked --bin moat-release -- promote v0.1.0
```

Stable promotion requires a clean worktree, an unused stable tag, a Cargo package version matching the stable tag, and a committed beta manifest whose version, target, archive filename, and URL tag match the stable version. It asks the release host for the beta asset named by the manifest and verifies the downloaded bytes against the manifest SHA-256 SRI hash before changing anything.

On success, promotion changes only the manifest download URL from the beta tag to the stable tag, commits only `release/manifest.json` with `chore(release): promote stable manifest for <tag>`, and creates the stable tag locally. It never pushes, never rebuilds the archive, and never recomputes the source fingerprint or runtime requirements. A missing beta asset, altered bytes, dirty worktree, existing stable tag, or host failure leaves no commit or tag behind. The stable URL points at the stable release asset that CI publishes later; until then the beta asset bytes remain the tested source of truth.

### Validate a release tag

```sh
cargo run --locked --bin moat-release -- validate-tag v0.1.0-beta.1
cargo run --locked --bin moat-release -- validate-tag v0.1.0 --commit <commit>
```

`validate-tag` is the single shared release-tag validation operation used by local pre-push checks and CI. It rejects malformed release tags, a Cargo package version that does not match the tag, a manifest whose version, target, channel, URL, or archive filename does not match the tag, a source fingerprint that does not match the tagged source, and a rebuilt archive whose SHA-256 SRI hash differs from the manifest. It accepts either a beta tag with the beta manifest URL or a stable tag with the stable manifest URL, including the URL-only manifest produced by stable promotion.

The command exports the tagged commit into a clean temporary Git snapshot before reading `Cargo.toml`, the release manifest, the source fingerprint, and rebuilding the archive through the pinned release environment. It validates the local tag ref by default and requires that local tag to exist; use `--commit <commit>` when validating without a local tag ref, as the pre-push hook and CI do with the pushed or checked-out commit id. Working-tree modifications and untracked files are ignored. Validation never contacts the release host and never pushes.

### Publish a verified release asset

```sh
cargo run --locked --bin moat-release -- publish v0.1.0-beta.1 <archive-path>
```

`publish` is the CI publication operation used after shared tag validation and a release archive build. It validates that the checkout's `Cargo.toml`, `release/manifest.json`, tag, target, channel, and archive filename agree, then copies the built archive under the manifest's archive filename and verifies its SHA-256 SRI hash before contacting the release host. The archive path may be a Nix store output whose basename has a store hash prefix; publication stages the bytes under the exact manifest asset filename.

Publication is retry-safe and never exposes a partial public release:

- If the release does not exist, it creates a draft (a prerelease for `v<version>-beta.1` tags, a normal release for stable tags), uploads the asset, downloads and verifies the uploaded bytes against the manifest hash, and only then publishes the release.
- If an unpublished draft already exists, it reuses the draft. A missing asset is uploaded and verified before publication; an existing asset with matching bytes is verified and then the draft is published without reuploading.
- If an existing asset has bytes that differ from the manifest hash, publication fails without overwriting or publishing. Retrying over that asset continues to fail closed.
- If a release is already published with matching asset bytes, retrying succeeds idempotently without changing the release. Publication never adds assets to or modifies an already published release, and never changes an existing release's channel flags.
- If draft creation, upload, verification, or publication fails, the release remains unpublished or already published as before; rerunning `publish` resumes a draft from its current state.

### Publish a stable release from the beta asset

```sh
cargo run --locked --bin moat-release -- publish-stable v0.1.0
```

`publish-stable` is the CI operation used by the stable-tag workflow. It accepts only a stable `v<version>` tag, checks that the Cargo package version and stable release manifest match the tag, verifies the shared source fingerprint, downloads the `v<version>-beta.1` asset through the release-host boundary, and verifies its bytes against the manifest SHA-256 SRI hash. It never builds an archive or modifies the beta release.

After verifying the beta bytes, it publishes those identical bytes to the stable release through the same retry-safe draft flow as `publish`: create or resume a draft, avoid overwriting an existing asset with different bytes, verify uploaded bytes before making the release public, and treat an already published release with matching bytes as idempotent. The beta release remains untouched.

### Pre-push routing

`lefthook.yml` runs `release/pre-push.sh` with `use_stdin: true` so the hook receives Git's `<local-ref> <local-sha> <remote-ref> <remote-sha>` lines. Every pushed tag ref is routed to `moat-release validate-tag <tag> --commit <sha>` (using `moat-release` from `PATH` when present, otherwise `cargo run --locked --quiet --bin moat-release --`). Malformed release-like tags are rejected. Ordinary branch pushes run `task check` with `NIX_MOAT_SKIP_RELEASE_ARCHIVE_TESTS=1`, which skips the tests that build the pinned release archive so they keep the existing check behavior and cost without rebuilding an archive; direct `task check` runs and tag workflows still run those archive tests, and tag validation still rebuilds the archive. An empty ref list or a mixed branch-and-tag push also runs `task check` in addition to validating tags.

### Main-branch cache warmer

`.github/workflows/cache-warmer.yml` triggers only on `push` to `main` when build-relevant paths change: `flake.nix`/`flake.lock`, `dev/flake.nix`/`dev/flake.lock`, `release/flake.nix`/`release/flake.lock`, `Cargo.toml`/`Cargo.lock`, `src/**`, `lib/**`, and `release/command/**`. Those inputs determine the pinned release environment, the development shell/tool closure, the compiled archive derivation, and the compiled release tooling used by tag checks. Documentation, tests, smoke-test material, manifest-only changes, and other workflow edits do not alter what the warmer populates and do not trigger it. There is no pull-request, tag, or scheduled trigger.

The warmer uses the same pinned actions, minimal `contents: read` permission, and normal repository token as the release workflows with no extra secrets and no external binary cache. It restores the shared GitHub Actions cache, warms the release archive and its dependencies (`nix build --no-link --no-write-lock-file ./release#archive`), the development shell/tool closure (`nix develop ./dev --command true`), and the release tooling build (`nix develop ./dev --command cargo build --locked --workspace`), then saves the shared cache paths (`/home/runner/.cargo`, `/home/runner/.cache/nix`, `/nix/store`, `/nix/var/nix/db`, and `target`) under the shared key. The key hashes all build-relevant lockfiles, flake files, Cargo manifest/lockfile, `src/**`, `lib/**`, and `release/command/**` so source and release-tooling changes save fresh caches while tag workflows restore the same key convention with a prefix fallback. It does not run `task check` or any other test gate and never publishes a release; warming only populates caches, so pull requests and ordinary main pushes gain no test or publication gate.

### Beta-tag workflow

`.github/workflows/beta-release.yml` triggers only on `push` tags matching `v*-beta*`, so stable tags never enter the beta publication path and malformed beta-like tags reach shared validation instead of skipping it. It has no pull-request or main-branch gate. The job uses `permissions: { contents: write }` with the normal `github.token` (no extra secrets) and pins every action to a full commit SHA. It restores only the GitHub Actions cache populated on the default branch; no external binary cache or Cachix is configured.

The workflow runs, in order: repository checks through the development Nix shell (`nix develop ./dev --command task check`), shared `moat-release validate-tag` against the tagged commit, an archive build through `./release#archive`, and `moat-release publish` with only the tag and built archive path. A failure at any earlier step contacts no release host; `publish` verifies the manifest and archive hash before its first host call and only publishes after upload verification succeeds. CI passes the normal repository token to `gh` as `GH_TOKEN`.

The Nix cache restore expects a default-branch cache keyed by `nix-moat-nix-store-v1-<runner-os>-<hash of all build-relevant inputs: flake.lock, dev/flake.lock, release/flake.lock, flake.nix, dev/flake.nix, release/flake.nix, Cargo.lock, Cargo.toml, src/**, lib/**, release/command/**>` (restore prefix `nix-moat-nix-store-v1-<runner-os>-`) covering `/home/runner/.cargo`, `/home/runner/.cache/nix`, `/nix/store`, `/nix/var/nix/db`, and `target`. The main-branch cache warmer populates that key.

### Stable-tag workflow

`.github/workflows/stable-release.yml` triggers only on `push` tags matching `v*` and not `v*-beta*`, so beta tags never enter stable publication and malformed stable-like release tags reach shared validation and fail closed. It uses the same pinned actions, minimal `contents: write` permission, normal `github.token`, and default-branch cache restore as the beta workflow, and adds no pull-request or main-branch gate.

The workflow runs no repository checks (`task check`) and builds no release archive. It invokes only `moat-release publish-stable "$RELEASE_TAG"`, which performs shared stable tag/manifest/Cargo/fingerprint validation, downloads and verifies the tested beta asset, and publishes the identical bytes through a draft stable release that becomes public only after upload verification. A missing or altered beta asset prevents stable publication, retries resume safely, and existing assets with different bytes are never overwritten.

### Replaceable boundaries

- `NIX_MOAT_RELEASE_ENVIRONMENT`: optional executable replacing the release environment for tests. It is invoked with `build-archive <repo> <version> <target>` (prints the archive path), `baseline <repo>` (prints the release baseline JSON), or `source-fingerprint <repo>` (prints the 64-character SHA-256 hex fingerprint). Release-tag validation passes its clean tagged snapshot path as `<repo>`. When unset, the command uses Nix and the pinned `release/flake.nix`. Beta creation and release-tag validation use this boundary for archive builds, baseline reads, or fingerprint computation; promotion contacts only the release host, archive publication never rebuilds or recomputes the fingerprint, and stable publication verifies the fingerprint without rebuilding an archive.
- `NIX_MOAT_RELEASE_HOST`: optional executable replacing `gh` for external release-host operations. Stable promotion invokes it as `<host> release download <beta-tag> --pattern <archive-file-name> --dir <directory> --clobber`, the same arguments as `gh release download`, and expects the asset to be written as `<directory>/<archive-file-name>`. Archive and stable publication use the same `gh` command family: `release view <tag> --json isDraft,isPrerelease,assets`, `release create <tag> --draft --verify-tag --title <tag> --notes <notes> [--prerelease]`, `release upload <tag> <asset-path>` without `--clobber`, `release download <tag> --pattern <asset> --dir <directory> --clobber` to verify bytes, and `release edit <tag> --draft=false --prerelease=<bool>`. Beta creation and release-tag validation never contact this boundary; only operations that need the release host use it.
