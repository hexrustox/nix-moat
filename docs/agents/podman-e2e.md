# Rootless Podman checks

These ignored checks drive real Nix and rootless Podman and are slow, especially cold runs that build and boot real containers. Run only the check whose area your change touches: `warm_only` exercises the shared dependency and binaries store volumes; `end_to_end` exercises the host devshell over an immutable binaries volume; `base_image` exercises the optional base image and resulting moat image. Run more than one only when the change spans those areas.

## Prerequisites

- Nix with flakes enabled, Git, and a working rootless Podman installation (`podman info --format '{{.Host.Security.Rootless}}'` prints `true`).
- `warm_only` and `end_to_end` require `fuse-overlayfs` on `PATH` and a usable `/dev/fuse` device as explicit host prerequisites. `fuse-overlayfs` is not bundled in the devshell, and missing or unusable host FUSE support fails the prerequisite check explicitly with no copy fallback. `end_to_end` also runs the multi-lower FUSE prerequisite canary before lifecycle work.
- Network access or configured substituters when a volume is cold. Warming can also use the host Nix store read-only as a local substituter when the host and pinned image support it; otherwise it falls back to the configured substituters. Set `NIX_MOAT_E2E_DISABLE_HOST_STORE=1` to force that fallback.
- `end_to_end` additionally requires rootless overlay volume support with explicit `upperdir` and `workdir` paths. Its canary probe fails the run before the lifecycle checks when that support is unavailable; there is no fallback. `warm_only` uses default Podman volume options and does not require overlay support.

## Run

Run all checks:

```sh
cargo nextest run --locked --test podman_e2e --run-ignored only --no-capture
```

Filter to one check:

```sh
cargo nextest run --locked --test podman_e2e --run-ignored only --no-capture warm_only
cargo nextest run --locked --test podman_e2e --run-ignored only --no-capture end_to_end
cargo nextest run --locked --test podman_e2e --run-ignored only --no-capture base_image
```

`--no-capture` shows substitution/copy diagnostics on stderr. Set `NIX_MOAT_E2E_PHASE_TIMINGS=1` to also print phase timings.

## Persistent volumes

The checks reuse two Podman volumes across runs:

- `nix-moat-e2e-test-store-deps` holds shared dependencies. It is additive and unlabeled; removing it is the only way to reset or compact it.
- `nix-moat-e2e-test-store-binaries` holds project binaries and is rebuilt when its key or required paths are invalid. Recreating the dependency volume does not force a rebuild of a still-valid binaries volume.

Reset only the dependency volume, then let the next run recreate and warm it:

```sh
podman volume rm nix-moat-e2e-test-store-deps
```

Force a cold rebuild of both base volumes:

```sh
podman volume rm nix-moat-e2e-test-store-deps nix-moat-e2e-test-store-binaries
```
