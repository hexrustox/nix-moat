# AGENTS.md

nix-moat runs a project's Nix devshell tools inside a persistent, per-project rootless Podman container (the **moat container**). A project exposes a **host devshell** that starts the container and a **moat devshell** that defines the project environment inside it. The **moat launcher** and **moat server** come from the image. The **moat client**, `moat`, forwards commands from the host devshell to the server.

## Checks

No CI or pre-commit hooks. Run before finishing:

- `cargo fmt --check`
- `cargo clippy --all-targets --all-features --locked -- -D warnings` — workspace lints are only `warn`, so `-D warnings` enforces them.
- `cargo test --locked` — the default test pass requires no Nix, Podman, network, or rootless setup.
- `typos`
- `nixfmt --check flake.nix dev/flake.nix lib/default.nix tests/e2e/fixture/flake.nix` when Nix files change; the flakes define no `nix fmt` output.

### Rootless Podman checks

See `docs/agents/podman-e2e.md`.

## Rust

When writing Rust code, load the `rust-best-practices` skill.

## Messages

- When adding or changing a user-facing error message, follow `docs/agents/error-message.md`.
- When adding or changing a **State message**, follow `docs/agents/state-message.md`.
- When adding or changing a **moat server** log message, follow `docs/agents/log-message.md`.
- When quoting a literal value in a message, follow `docs/agents/quoting-in-messages.md`.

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
