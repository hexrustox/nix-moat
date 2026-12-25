# Rootless Podman checks

`tests/podman_e2e.rs` has two ignored rootless Podman checks: `warm_only` bootstraps, reuses, and updates the two shared base store volumes (dependencies and binaries), including missing, incomplete/additive dependency convergence, failed in-place dependency updates that retain the existing volume and converge on retry, stale/missing binaries rebuilds, independence, copy preservation, exclusive lock serialization, and failure cleanup; `end_to_end` runs the fixture project through a disposable overlay upper over the immutable binaries base, fresh host devshell entry, moat devshell cache publication, fixture moat package forwarding, reuse while the moat container is running, restart of a stopped container, and manual teardown recreating the container while restoring the cached moat devshell. They require Nix with flakes enabled, Git, a working rootless Podman installation (`podman info --format '{{.Host.Security.Rootless}}'` prints `true`) whose rootless overlay volume mode supports explicit `upperdir` and `workdir` paths, and network access or configured substituters when a base layer volume is cold. Before `end_to_end` starts its host lifecycle checks, a disposable canary container against the pinned moat image probes rootless overlay volume support; any canary failure is an explicit prerequisite failure and there is no silent fallback to copying the binaries base.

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

Warming containers optionally use the host Nix store as a read-only local substituter alongside the image's configured network substituters. Before enabling it, the harness probes the host layout (`/nix/store/.links`, readable `/nix/var/nix/db/db.sqlite` and `/nix/var/nix/db/schema`, `/nix/var/nix/profiles/per-user`, `/nix/var/nix/temproots`, and `/nix/var/nix/gcroots/per-user`) and checks that the pinned moat image's Nix can query that store read-only in a disposable probe container. When supported, the warming container mounts host `/nix` read-only at `/host-nix/nix` and sets `NIX_CONFIG` with `extra-experimental-features = read-only-local-store` and `extra-substituters = local?root=/host-nix&read-only=true&trusted=true`. The host store and Nix state are mounted read-only and left unchanged, and no persistent substitution cache or additional volume is introduced. On a missing, incompatible, or unusable host layout or image, the probe prints a diagnostic and falls back cleanly to the normal configured substituters, so both checks still pass where host-store substitution is unavailable. Paths absent from both the host store and configured substituters still require network access or configured substituters.

Nix store verification is deduplicated only within one test process: results are keyed by the volume's name, creation time, mountpoint, and a snapshot of its store entries and validity database, together with the verified store paths. An unchanged volume skips repeated `nix store verify` container runs while still checking required path existence and validity-database presence on every call; dependency updates, binaries replacement, or volume recreation invalidate prior results, and newly required store paths under an unchanged state are verified without rechecking paths already proven for that state. Nothing is persisted or reused across runs.

The checks keep two base store volumes between runs. `nix-moat-e2e-test-store-deps` is the unlabeled dependency volume: it holds the pinned nixpkgs and rust-overlay inputs, Rust toolchain, build tools, moat image support paths, and cargo crate sources. A missing dependency volume is created and warmed; a complete one is reused without mutation or layer work; an incomplete one gains the missing required paths on top of the existing volume while retaining its identity and existing contents. The dependency volume is never labeled, compared, replaced, or automatically removed, so manual removal is its reset and compaction mechanism; an older label on an existing volume is ignored until manual removal. `nix-moat-e2e-test-store-binaries` is the keyed binaries volume: it records the project binaries layer key in a Podman volume label, is reusable only when that label matches and every required binary path is present, and otherwise rebuilds independently in a staging copy of the converged dependency volume before replacing the base volume by atomic rename. Removing or recreating the dependency volume does not invalidate a valid binaries volume.

The warm-only check exercises missing, complete, and incomplete/additive dependency volumes, additive convergence retaining volume identity and old paths, deterministic failed in-place dependency updates that retain the existing volume and previously valid paths while permitting harmless partial additions, converge on retry, and leave the binaries volume untouched, stale and missing-path binaries rebuilds, binaries independence, staged copy markers and source immutability, lock serialization, failure cleanup, and final reuse deterministically. The end-to-end check mounts `nix-moat-e2e-test-store-binaries` as the single immutable overlay lower at `/nix` using `--volume <binaries-volume>:/nix:O,upperdir=<path>,workdir=<path>`, where the `upper` and `work` directories live in a tracked disposable per-run Podman volume on the same Podman storage filesystem. Fixture moat packages are built only into the per-run upper, warmed dependency and project-binary paths remain in the lower, and the merged overlay store is observed inside the running moat container to verify its Nix validity database and `nix store verify --no-trust` checks rather than being inferred from the host-side upper delta. After success or failure, only the per-run upper/work volume and containers are removed; both base volumes remain unmutated. The overlay work directory retains overlayfs's internal `work` entry after a run, so cleanup removes the whole disposable volume rather than requiring an empty work directory.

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
