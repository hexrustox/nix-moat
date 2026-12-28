# Ticket workflow

Use this workflow for a spec (integration branch), typically `spec/<number>-<slug>`, and the tickets merged into it.

## Worktrees

Each spec or ticket has one branch and one worktree. Worktrees default to `.worktree/spec-<number>-<slug>` or `.worktree/ticket-<number>-<slug>` under the repository root; set `NIX_MOAT_WORKTREE_DIR` to use another base. The helper prints the worktree path and branch. In the command examples, replace angle-bracket values with the actual spec or ticket values.

A spec has branch `spec/<number>-<slug>` and is created from `main`:

```sh
scripts/worktree.sh create-spec <number> <slug>
```

When run from `main`, omit the base argument; otherwise pass the base branch as the last argument. Remove the spec worktree after the spec merges:

```sh
scripts/worktree.sh remove-spec <number> <slug>
```

Add `--delete-branch` to delete the merged spec branch as well.

A ticket has branch `ticket/<number>-<slug>` and is created from the integration branch:

```sh
scripts/worktree.sh create <number> <slug> <integration-branch>
```

When run from the integration branch, omit the base argument. Remove the ticket worktree after the ticket merges:

```sh
scripts/worktree.sh remove <number> <slug>
```

Add `--delete-branch` to delete the merged ticket branch as well.

## Implementer brief

Send each implementer a short brief that points to this workflow instead of restating it:

```text
Ticket: #<number> <title> (<issue URL>)
Worktree: <path>
Branch: <branch> from <integration-branch>
Scope:
- <what to implement>
- <files or seams to touch>
Checks: run `task check` in the worktree before reporting.
Rules: follow docs/agents/ticket-workflow.md; keep commits local and leave the issue tracker unchanged.
Report: files changed, `task check` result, and open problems or decisions.
```

Include the worktree path, branch, and scope in the brief. The linked workflow covers worktree setup, checks, and merge rules.

## Commits and tracker

- Commit on the ticket branch with an imperative subject.
- Keep work in local branches; do not push.
- Do not comment on, close, or edit issues unless asked.
- Leave `.agents/skills/` and `skills-lock.json` untouched unless asked.

## Merging

The merger runs from the integration worktree.

1. If the integration branch advanced since the ticket started, merge it into the ticket branch and resolve conflicts there.
2. Merge the ticket branch into the integration branch with `git merge --no-ff ticket/<number>-<slug>`. The `pre-merge-commit` hook runs `task check:fast`.
3. Run the targeted tests for the area the ticket changed, such as `cargo test --locked --test <target>` or `cargo test --locked <filter>`.
4. Remove the ticket worktree with the helper.

After the last ticket in a batch or spec merges, run `task check` on the integration tip. Report the work complete only after that full pass succeeds.

## Build caching

Keep each worktree's default `target/`; sharing `CARGO_TARGET_DIR` across concurrent worktrees serializes Cargo builds behind its lock. Per-merge targeted tests plus one full integration check provide the savings instead.
