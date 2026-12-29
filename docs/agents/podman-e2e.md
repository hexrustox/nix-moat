# Rootless Podman checks

These ignored checks drive real Nix and rootless Podman and are slow, especially cold runs that build and boot real containers. Run only the check whose area your change touches: `warm_only` exercises bootstrapping, reuse, invalidation, and clean-delta materialization of the two independent dependency and binaries base store volumes; `end_to_end` exercises the host devshell over the per-run FUSE composition of the dependency volume and binaries delta; `base_image` exercises the optional base image and resulting moat image. Run more than one only when the change spans those areas.

## Prerequisites

- Nix with flakes enabled, Git, and a working rootless Podman installation (`podman info --format '{{.Host.Security.Rootless}}'` prints `true`).
- `warm_only` and `end_to_end` require `fuse-overlayfs` on `PATH` and a usable `/dev/fuse` device as explicit host prerequisites. `fuse-overlayfs` is not bundled in the devshell, and missing or unusable host FUSE support fails the prerequisite check explicitly with no automatic copy fallback. `end_to_end` also runs the multi-lower FUSE prerequisite canary before lifecycle work; the canary verifies both read-only lowers and their fixed order, writes landing only in the upper, required empty Nix state directories surfacing through the composed mount, rootless Podman bind mounting of the composed directory, and cleanup on both success and injected failure paths.
- Network access or configured substituters when a volume is cold. Warming can also use the host Nix store read-only as a local substituter when the host and pinned image support it; otherwise it falls back to the configured substituters. Set `NIX_MOAT_E2E_DISABLE_HOST_STORE=1` to force that fallback.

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

`--no-capture` shows substitution and FUSE diagnostics on stderr. Set `NIX_MOAT_E2E_PHASE_TIMINGS=1` to also print phase timings.

## Persistent volumes

The checks keep two independent Podman base volumes across runs and compose them at use time with host-side FUSE instead of storing one full Nix store in either volume:

- `nix-moat-e2e-test-store-deps` owns dependency and pinned-source store paths. It is additive and unlabeled; removing it is the only way to reset or compact it. Dependency path or target changes force the binaries layer to rebuild through its chained layer key. After creating or updating it, warming normalizes its validity database through Nix's dump/init/load path and removes lock, reserved, WAL, and SHM files so the read-only lower holds only canonical database files and schema and cannot merge stale sidecars or lock state into the composed binaries database view.
- `nix-moat-e2e-test-store-binaries` is a delta containing only the store paths added on top of the dependency volume, including project binaries. It is labeled with the binaries layer key chained to the dependency layer key, and its validity database registers both dependency and binaries paths. It is not a standalone full store. When its key or required paths are stale or incomplete, warming composes it over the dependency volume with a short-lived FUSE mount (using `--option build-dir /tmp` so Nix build trees stay outside the composed `/nix` store and do not add build-directory metadata or copy-up of dependency state to the upper), materializes a clean staging volume, and promotes it with a backup/rename swap: the existing binaries volume is renamed to a backup, the staging volume is renamed into place, the previous volume is restored if promotion fails, and the backup is removed after success. A failed warm preserves the existing binaries volume and removes staging, work, and FUSE artifacts, and the published volume is always a complete clean staging layer.

A run composes the binaries volume first and the dependency volume second as read-only lowers over a disposable per-run upper/work volume, and `end_to_end` bind-mounts the composed host directory at `/nix`. The temporary per-run FUSE volumes, mounts, and processes are cleaned up on success and failure, and recreating the dependency volume does not force a rebuild of a still-valid binaries volume.

Reset only the dependency volume, then let the next run recreate and warm it while reusing a still-valid binaries delta:

```sh
podman volume rm nix-moat-e2e-test-store-deps
```

Reset only the binaries volume, then let the next run rebuild the delta over the existing dependency volume:

```sh
podman volume rm nix-moat-e2e-test-store-binaries
```

Force a cold rebuild of both base volumes:

```sh
podman volume rm nix-moat-e2e-test-store-deps nix-moat-e2e-test-store-binaries
```
