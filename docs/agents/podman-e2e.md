# Rootless Podman checks

These ignored checks drive real Nix and rootless Podman and are slow, especially cold runs that build and boot real containers. `end_to_end` exercises the host devshell lifecycle (fresh entry, container reuse and restart, manual teardown, moat devshell cache restoration, command wrappers, forwarded environment, fixture package forwarding, and cleanup) plus the two independent freshness axes (watch-file refresh preserving container identity and filesystem state, updated environment and tools, active-command interruption, failed cache regeneration preserving the old server, empty watch files refreshing without container recreation, and container recreation with cached devshell reuse after moat image or Podman creation option changes). `base_image` exercises the optional base image and resulting moat image (image contract, environment and filesystem isolation, archive validation, deterministic builds, and base-backed container lifecycle). Run only the check whose area your change touches, and run both only when the change spans those areas.

## Prerequisites

- Nix (`nix` and `nix-store`) with flakes enabled, Git, and a working rootless Podman installation (`podman info --format '{{.Host.Security.Rootless}}'` prints `true`).
- Network access or configured substituters when the shared store volume is cold or the pinned nixpkgs source is not yet in the host Nix store. A cold shared volume is populated from the loaded fixture moat image and then seeded with the pinned nixpkgs source resolved on the host; other fixture inputs such as `rust-overlay` may still need network access or configured substituters inside the container.

## Run

Run both checks:

```sh
cargo nextest run --locked --test podman_e2e --run-ignored only --no-capture
```

Filter to one check:

```sh
cargo nextest run --locked --test podman_e2e --run-ignored only --no-capture end_to_end
cargo nextest run --locked --test podman_e2e --run-ignored only --no-capture base_image
```

`--no-capture` shows checks' diagnostics on stderr. Set `__NIX_MOAT_E2E_PHASE_TIMINGS=1` to also print phase timings on stderr.

## Fixture checkout

Each check materializes a temporary fixture project whose flake consumes the live nix-moat checkout:

- The `nix-moat` input is a `git+file:` input pointing at the canonical checkout, which is also mounted read-only into the fixture's **moat container** at the same absolute path as on the host. Tracked working-tree changes, including uncommitted edits, are visible to the fixture; untracked files and ignored build output are not. Stage new source files with `git add` before running a check. The mount is read-only so a check cannot modify your checkout.
- The `dev` input is a `git+file:` input with `?dir=dev` pointing at the checkout's `dev` directory, and the fixture's `nixpkgs` and `rust-overlay` inputs follow `dev/nixpkgs` and `dev/rust-overlay`, keeping `dev/flake.lock` as the single pin for both.
- Fixture lock generation allows dirty tracked Git inputs and commits the resulting `flake.lock` in the temporary fixture project. Materialization also records a fingerprint of the checkout's tracked working-tree files and its `dev` directory when the lock is generated, and the checks verify that fingerprint before fixture evaluation and before each moat container host entry. A tracked checkout change made after lock generation fails visibly—including a change outside `dev/` or in a checkout that was clean at lock time—and the error tells you to rerun the check to regenerate the fixture state. Nix also checks dirty Git inputs by NAR hash.
- The temporary fixture tracks `fixture-watch.txt` as the watched input for the independent freshness scenarios and reads `podman-options.json` for container creation options; the check mutates both files to exercise watch-file and Podman creation option changes without touching the nix-moat checkout.
- For linked Git worktrees, the checkout's `.git` file points to the repository's shared Git metadata directory outside the checkout. That shared directory is mounted read-only at the same absolute path so container-side Git flake input evaluation can resolve the worktree; regular checkouts need only the checkout mount.

## Shared store volume

Both checks use one shared persistent Podman volume, `nix-moat-e2e-test-store`, mounted read-write at `/nix`. The checks create it on demand when absent and never remove it, and they make no assertions about its initial contents. It may already contain store paths from previous checks or images, so the checks do not assume a cold or empty `/nix` tree and may run concurrently.

After the fixture **moat image** is loaded and before the first fixture **moat container** starts, each check resolves the pinned nixpkgs source on the host through the dev flake's `nixpkgs` input and seeds that store path into the shared volume through the loaded fixture **moat image**. Seeding checks whether the path is already valid in the shared store and skips unnecessary imports when it is; otherwise it exports the path from the host store and imports it into the shared volume. Seeding is idempotent and serialized across concurrently running checks so concurrent checks cannot corrupt the shared Nix store. Failures distinguish nixpkgs source resolution from shared-store seeding.

Reset the shared volume manually:

```sh
podman volume rm nix-moat-e2e-test-store
```

The next run recreates it; a cold volume requires network access or configured substituters on the host to fetch the pinned source and may be slower.
