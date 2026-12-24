# AGENTS.md

nix-moat runs a project's Nix devshell tools inside a persistent, per-project rootless Podman container (the **moat container**). A project exposes a **host devshell** that starts the container and a **moat devshell** that runs the **moat server** inside it. The **moat client**, `moat`, forwards commands from the host devshell to the server.

## Checks

No CI or pre-commit hooks. Run before finishing:

- `cargo fmt --check`
- `cargo clippy --all-targets --all-features --locked -- -D warnings` — workspace lints are only `warn`, so `-D warnings` enforces them.
- `cargo test --locked` — the default test pass requires no Nix, Podman, network, or rootless setup.
- `typos`
- `nixfmt --check flake.nix dev/flake.nix lib/default.nix tests/e2e/fixture/flake.nix` when Nix files change; the flakes define no `nix fmt` output.

## Rootless Podman checks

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

Each ignored check prints phase timing lines to stderr as `nix-moat e2e phase: <slash/path>: <seconds>s`, visible with `--nocapture`, ending with a root total line. Timing is diagnostic only and does not affect the check assertions.

The checks keep three base store volumes between runs: `nix-moat-e2e-test-store-deps` holds the pinned nixpkgs and rust-overlay inputs, Rust toolchain, build tools, and moat image support paths; `nix-moat-e2e-test-store-crates` adds the cargo crate sources; `nix-moat-e2e-test-store-binaries` adds the compiled project binaries. Each volume records its layer key in a Podman volume label, so stale or missing layers and the layers after them rebuild automatically when inputs change. The warm-only check exercises these stale/missing cascades deterministically and restores the valid warm base volumes afterwards. To force a cold rebuild, remove the base volumes:

```sh
podman volume rm nix-moat-e2e-test-store-deps nix-moat-e2e-test-store-crates nix-moat-e2e-test-store-binaries
```

The end-to-end check copies the binaries layer to a disposable per-run volume and removes only that copy after the run; the three base volumes remain.

## Rust

When writing Rust code, load the `rust-best-practices` skill.

## Error messages

When adding or changing user-facing error messages, follow `docs/agents/error-message.md`.

## Nix

When working with `nix` or flakes, check the Nix manual. See `docs/agents/nix.md`.

## Testing

When writing tests in a TDD cycle, load the `writing-tests` skill.

## User-managed files

`.agents/skills/` and `skills-lock.json` are user-managed.

## Agent skills

### Issue tracker

Issues live in GitHub Issues for `hexrustox/nix-moat`. See `docs/agents/issue-tracker.md`.

### Domain docs

Single-context layout (`GLOSSARY.md` + `docs/adr/` at repo root). See `docs/agents/domain.md`.
