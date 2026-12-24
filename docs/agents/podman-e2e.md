# Rootless Podman checks

`tests/podman_e2e.rs` has two ignored rootless Podman checks: `warm_only` bootstraps, reuses, and invalidates the shared store-layer volumes (deps, crates, binaries) including stale/missing label cascade rebuilds, exclusive lock serialization, and failure cleanup; `end_to_end` runs the fixture project through fresh host devshell entry, moat devshell cache publication, fixture moat package forwarding, reuse while the moat container is running, restart of a stopped container, and manual teardown recreating the container while restoring the cached moat devshell. They require Nix with flakes enabled, Git, a working rootless Podman installation (`podman info --format '{{.Host.Security.Rootless}}'` prints `true`), and network access or configured substituters when a base layer volume is cold.

Run both checks:

```sh
cargo test --test podman_e2e --locked -- --ignored --nocapture
```

Run one check with a filter:

```sh
cargo test --test podman_e2e --locked -- --ignored --nocapture warm_only
cargo test --test podman_e2e --locked -- --ignored --nocapture end_to_end
```

Each ignored check prints diagnostic-only phase timing lines to stderr as `nix-moat e2e phase: <slash/path>: <seconds>s`, visible with `--nocapture` and ending with a root total line.

The checks keep three base store volumes between runs: `nix-moat-e2e-test-store-deps` holds the pinned nixpkgs and rust-overlay inputs, Rust toolchain, build tools, and moat image support paths; `nix-moat-e2e-test-store-crates` adds the cargo crate sources; `nix-moat-e2e-test-store-binaries` adds the compiled project binaries. Each volume records its layer key in a Podman volume label, so stale or missing layers and the layers after them rebuild automatically when inputs change. The warm-only check exercises these stale/missing cascades deterministically and restores the valid warm base volumes afterwards. To force a cold rebuild, remove the base volumes:

```sh
podman volume rm nix-moat-e2e-test-store-deps nix-moat-e2e-test-store-crates nix-moat-e2e-test-store-binaries
```

The end-to-end check copies the binaries layer to a disposable per-run volume and removes only that copy after the run; the three base volumes remain.
