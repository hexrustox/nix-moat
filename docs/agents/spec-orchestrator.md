# Spec orchestrator

This document adds nix-moat worktree, subagent role, check, and build-caching conventions to the `implement-spec` workflow.

Implementer subagents follow `docs/agents/ticket-implementer.md`. Merger subagents follow `docs/agents/ticket-merger.md`.

## Worktrees

Each spec or ticket has one branch and one worktree. Worktrees default to `.worktree/spec-<number>-<slug>` or `.worktree/ticket-<number>-<slug>` under the repository root; set `NIX_MOAT_WORKTREE_DIR` to use another base. The helper prints the worktree path and branch.

A spec has branch `spec/<number>-<slug>` and is created from `main`:

```sh
scripts/worktree.sh create-spec <number> <slug> [base]
```

When run from `main`, omit `[base]`; otherwise pass the base branch as the last argument. Remove the spec worktree after the spec merges:

```sh
scripts/worktree.sh remove-spec <number> <slug>
```

Add `--delete-branch` to delete the merged spec branch as well.

A ticket has branch `ticket/<number>-<slug>` and is created from the integration branch:

```sh
scripts/worktree.sh create <number> <slug> [base]
```

When run from the integration branch, omit `[base]`; otherwise pass the base branch as the last argument. Remove the ticket worktree after its merge:

```sh
scripts/worktree.sh remove <number> <slug>
```

Add `--delete-branch` to delete the merged ticket branch as well.

## Final check

After the final ticket merges and any review fixes land, run `task check` on the integration tip. Report work complete only after that full pass succeeds.

## Build caching

Keep each worktree's default `target/`; sharing `CARGO_TARGET_DIR` across concurrent worktrees serializes Cargo builds behind its lock. Per-merge targeted tests plus one full integration check provide the savings instead.
