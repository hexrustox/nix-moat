# Release

Run the release task from a clean worktree on `x86_64-linux`:

```sh
task release
```

The task prompts for a new package version (without a leading `v`) and then:

1. Updates `Cargo.toml` to that version.
2. Syncs `Cargo.lock` with `cargo update --workspace`.
3. Builds the deterministic **release archive** through `./release#archive` and computes its SHA-256 SRI hash.
4. Updates the archive hash in `lib/prebuilt.nix`.
5. Runs `task check`.
6. Commits `Cargo.toml`, `Cargo.lock`, and `lib/prebuilt.nix` with `convco commit`.
7. Creates the annotated **release tag** `v<version>`.

The task never pushes. On any failure it stops immediately, leaving any changes in the worktree without creating a commit or tag.

Pushing the release commit and tag triggers `.github/workflows/release.yml`, which builds the same `./release#archive` output and publishes it as the GitHub release asset.

## Release cache warmer

`.github/workflows/cache-warmer.yml` runs on pushes to `main` that change `release/flake.lock` or `lib/rust-version.nix`. It enters the release devshell with `nix develop ./release --command true`, warming the pinned Nixpkgs dependencies and the rust-overlay Rust toolchain in the Nix store. The warmed `/home/runner/.cache/nix`, `/nix/store`, and `/nix/var/nix/db` paths are saved in the GitHub Actions cache under a key derived from those two inputs.

`.github/workflows/release.yml` restores that cache before building the release archive, using the exact key with a prefix fallback to the newest previous release cache. It never saves the cache; only the warmer populates it.
