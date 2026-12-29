# Rootless Podman checks

These ignored checks drive real Nix and rootless Podman and are slow, especially cold runs that build and boot real containers. `end_to_end` exercises the host devshell lifecycle (fresh entry, container reuse and restart, manual teardown, moat devshell cache restoration, command wrappers, forwarded environment, fixture package forwarding, and cleanup). `base_image` exercises the optional base image and resulting moat image (image contract, environment and filesystem isolation, archive validation, deterministic builds, and base-backed container lifecycle). Run only the check whose area your change touches, and run both only when the change spans those areas.

## Prerequisites

- Nix (`nix` and `nix-store`) with flakes enabled, Git, and a working rootless Podman installation (`podman info --format '{{.Host.Security.Rootless}}'` prints `true`).
- Network access or configured substituters when the shared store volume is cold. A cold volume fills through normal Nix substitution inside check containers.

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

## Shared store volume

Both checks use one shared persistent Podman volume, `nix-moat-e2e-test-store`, mounted read-write at `/nix`. The checks create it on demand when absent and never remove it, and they make no assertions about its contents. It may already contain store paths from previous checks or images, so the checks do not assume a cold or empty `/nix` tree and may run concurrently.

Reset the shared volume manually:

```sh
podman volume rm nix-moat-e2e-test-store
```

The next run recreates it; a cold volume requires network access or configured substituters and may be slower.
