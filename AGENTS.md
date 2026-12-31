# AGENTS.md

nix-moat runs a project's Nix devshell tools inside a persistent, per-project rootless Podman container (the **moat container**). A project exposes a **host devshell** that starts the container and a **moat devshell** that defines the project environment inside it. The **moat launcher** and **moat server** come from the image. The **moat client**, `moat`, forwards commands from the host devshell to the server.

## Checks

Run `task check` before finishing.

### Rootless Podman checks

See `docs/agents/podman-e2e.md`.

## Commits

When creating a commit, follow `docs/agents/commits.md`.

## Spec and ticket workflow

- Spec orchestrator: follow `docs/agents/spec-workflow/spec-orchestrator.md`.
- Ticket implementer: follow `docs/agents/spec-workflow/ticket-implementer.md`.
- Ticket merger: follow `docs/agents/spec-workflow/ticket-merger.md`.

## Rust

When changing `.rs` files, load the `rust-best-practices` skill.

## Messages

- When adding or changing a user-facing error message, follow `docs/agents/messages/error-message.md`.
- When adding or changing a **State message**, follow `docs/agents/messages/state-message.md`.
- When adding or changing a **moat server** log message, follow `docs/agents/messages/log-message.md`.
- When quoting a literal value in a message, follow `docs/agents/messages/quoting-in-messages.md`.

## Nix

When working with `nix` or flakes, check the Nix manual. See `docs/agents/nix.md`.

## Releases

- Consumer guide for prebuilt binaries, local compilation, and runtime-library requirements: `docs/prebuilt-binaries.md`.
- Maintainer release procedure: `release/README.md`.
- Rationale and release contract: `docs/adr/0013-prebuilt-release-binaries.md`.

## Testing

When writing tests in a TDD cycle, load the `writing-tests` skill.

## User-managed files

`.agents/skills/` and `skills-lock.json` are user-managed.

## Agent skills

### Issue tracker

Issues live in GitHub Issues for `hexrustox/nix-moat`. See `docs/agents/issue-tracker.md`.

### Domain docs

Single-context layout (`GLOSSARY.md` + `docs/adr/` at repo root). See `docs/agents/domain.md`.
