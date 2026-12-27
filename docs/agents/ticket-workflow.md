# Ticket workflow

Use this workflow for tickets merged into an integration branch, typically `spec/<number>-<slug>`.

## Worktrees

One ticket has one branch, `ticket/<number>-<slug>`, and one worktree created from the integration branch. Create both with the helper:

```sh
scripts/ticket-worktree.sh create 162 shared-process-seam spec/150-deduplicate-test-seams
```

The helper prints the worktree path and branch. Worktrees default to `.worktree/ticket-<number>-<slug>` under the repository root; set `NIX_MOAT_WORKTREE_DIR` to use another base. When run from the integration branch, omit the base argument.

Remove the worktree after the ticket merges:

```sh
scripts/ticket-worktree.sh remove 162 shared-process-seam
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
Checks: run `scripts/check.sh` in the worktree before reporting.
Rules: follow docs/agents/ticket-workflow.md; keep commits local and leave the issue tracker unchanged.
Report: files changed, `scripts/check.sh` result, and open problems or decisions.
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
2. Merge the ticket branch into the integration branch with `git merge --no-ff ticket/<number>-<slug>`. The `pre-merge-commit` hook runs `scripts/check.sh --fast`.
3. Run the targeted tests for the area the ticket changed, such as `cargo test --locked --test <target>` or `cargo test --locked <filter>`.
4. Remove the ticket worktree with the helper.

After the last ticket in a batch or spec merges, run `scripts/check.sh` on the integration tip. Report the work complete only after that full pass succeeds.

## Build caching

Keep each worktree's default `target/`; sharing `CARGO_TARGET_DIR` across concurrent worktrees serializes Cargo builds behind its lock. Per-merge targeted tests plus one full integration check provide the savings instead.
