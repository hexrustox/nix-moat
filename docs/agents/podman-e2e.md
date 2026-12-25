# Rootless Podman checks

`tests/podman_e2e.rs` has two ignored rootless Podman checks: `warm_only` bootstraps, reuses, and updates the two shared base store volumes (dependencies and binaries), including missing, incomplete/additive dependency convergence, stale/missing binaries rebuilds, independence, copy preservation, exclusive lock serialization, and failure cleanup; `end_to_end` runs the fixture project through fresh host devshell entry, moat devshell cache publication, fixture moat package forwarding, reuse while the moat container is running, restart of a stopped container, and manual teardown recreating the container while restoring the cached moat devshell. They require Nix with flakes enabled, Git, a working rootless Podman installation (`podman info --format '{{.Host.Security.Rootless}}'` prints `true`), and network access or configured substituters when a base layer volume is cold.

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

The checks keep two base store volumes between runs. `nix-moat-e2e-test-store-deps` is the unlabeled dependency volume: it holds the pinned nixpkgs and rust-overlay inputs, Rust toolchain, build tools, moat image support paths, and cargo crate sources. A missing dependency volume is created and warmed; a complete one is reused without mutation or layer work; an incomplete one gains the missing required paths on top of the existing volume while retaining its identity and existing contents. The dependency volume is never labeled, compared, replaced, or automatically removed, so manual removal is its reset and compaction mechanism; an older label on an existing volume is ignored until manual removal. `nix-moat-e2e-test-store-binaries` is the keyed binaries volume: it records the project binaries layer key in a Podman volume label, is reusable only when that label matches and every required binary path is present, and otherwise rebuilds independently in a staging copy of the converged dependency volume before replacing the base volume by atomic rename. Removing or recreating the dependency volume does not invalidate a valid binaries volume.

The warm-only check exercises missing, complete, and incomplete/additive dependency volumes, additive convergence retaining volume identity and old paths, stale and missing-path binaries rebuilds, binaries independence, staged copy markers and source immutability, lock serialization, failure cleanup, and final reuse deterministically. The end-to-end check copies the binaries base layer to a disposable per-run volume, removes only that copy after the run, and leaves both base volumes unmutated.

An older third base volume, `nix-moat-e2e-test-store-crates`, is obsolete and ignored by the checks. The harness and tests never use, mutate, or automatically delete it; remove it manually once when convenient:

```sh
podman volume rm nix-moat-e2e-test-store-crates
```

To reset or compact only the dependency volume, remove it manually and let the next run create and warm a fresh one:

```sh
podman volume rm nix-moat-e2e-test-store-deps
```

To force a cold rebuild of both active base volumes, remove them manually:

```sh
podman volume rm nix-moat-e2e-test-store-deps nix-moat-e2e-test-store-binaries
```
