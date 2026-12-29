# Spec orchestrator

This document adds nix-moat worktree, subagent role, check, and build-caching conventions to the `implement-spec` workflow.

Implementer subagents follow `docs/agents/spec-workflow/ticket-implementer.md`. Merger subagents follow `docs/agents/spec-workflow/ticket-merger.md`.

## Worktrees

Each spec or ticket has one branch and one worktree. Worktrees live under the main checkout root at `.worktree/spec-<number>-<slug>` or `.worktree/ticket-<number>-<slug>`. Resolve the main checkout root with `main_root="$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")"`; this works from inside a worktree too.

A spec has branch `spec/<number>-<slug>` and is created from `main`:

```sh
git worktree add -b spec/<number>-<slug> "$main_root/.worktree/spec-<number>-<slug>" main
```

After the spec merges, remove its worktree, then delete its branch from the main checkout:

```sh
git worktree remove "$main_root/.worktree/spec-<number>-<slug>"
git -C "$main_root" branch -d spec/<number>-<slug>
```

A ticket has branch `ticket/<number>-<slug>` and is created from the integration branch:

```sh
git worktree add -b ticket/<number>-<slug> "$main_root/.worktree/ticket-<number>-<slug>" <integration-branch>
```

After the ticket merges, remove its worktree, then delete its branch from the integration worktree:

```sh
git worktree remove "$main_root/.worktree/ticket-<number>-<slug>"
git -C <integration-worktree> branch -d ticket/<number>-<slug>
```

## Final check

After the final ticket merges and any review fixes land, run `task check` on the integration tip. Report work complete only after that full pass succeeds.

## Build caching

Keep each worktree's default `target/`; sharing `CARGO_TARGET_DIR` across concurrent worktrees serializes Cargo builds behind its lock. Per-merge targeted tests plus one full integration check provide the savings instead.
