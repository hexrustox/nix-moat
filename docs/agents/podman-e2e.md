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

## Environment contract in checks

The checks exercise the production `__NIX_MOAT_*` contract through generated devshell hooks and real containers. Managed host hooks export `__NIX_MOAT_CTL_CONFIG` and `__NIX_MOAT_CLIENT_CONFIG`, invoke `moat-ctl shell-hook`, and evaluate its emitted `__NIX_MOAT_PROJECT_ROOT`, `__NIX_MOAT_CONTAINER`, and `PATH` assignments; the **moat devshell** hook exports `__NIX_MOAT_COMMAND_WRAPPER_PACKAGES`. `end_to_end` verifies that `moat-ctl shell-hook` places built-in, explicit wrapper, runtime wrapper, and remaining `PATH` entries in order and is idempotent across repeated hook evaluation, and verifies runtime wrapper publication and reserved names, container and cache reuse, and that changing only `moatDevShellName` preserves both until **manual teardown** and cache deletion. `base_image` evaluates the fragments and verifies the hook exports, the control configuration's `managedHostBinPaths`, shell-hook delegation, and `PATH` passthrough.

Binaries capture and remove their complete owned set at process entry, and validate only values consumed by the active subcommand or branch; unused empty or malformed values are ignored. Capture/removal and branch-scoped validation are covered primarily by the compiled-binary integration suites (`ctl`, `forwarding`, and `launcher`), whose workspaces remove inherited `__NIX_MOAT_*` variables before injecting values under test. Rootless checks rely on freshly generated hooks and container fixtures rather than inherited owned variables. Use only the `__NIX_MOAT_*` prefix for test-only variables such as `__NIX_MOAT_E2E_PHASE_TIMINGS`, and do not add legacy aliases.

## Shared store volume

Both checks use one shared persistent Podman volume, `nix-moat-e2e-test-store`, mounted read-write at `/nix`. The checks create it on demand when absent and never remove it, and they make no assertions about its contents. It may already contain store paths from previous checks or images, so the checks do not assume a cold or empty `/nix` tree and may run concurrently.

Reset the shared volume manually:

```sh
podman volume rm nix-moat-e2e-test-store
```

The next run recreates it; a cold volume requires network access or configured substituters and may be slower.
