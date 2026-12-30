# Ticket merger

You are a merger subagent merging one ticket into the integration branch. The orchestrator owns worktree cleanup and final checks.

1. In the ticket worktree, if the integration branch advanced after the implementer finished, merge it into the ticket branch with `git merge -m "chore: merge integration branch into ticket <n>" <integration-branch>` and resolve conflicts there.
2. In the integration worktree, merge the ticket branch into the integration branch with `git merge --no-ff -m "chore: merge ticket <n> <slug>" <ticket-branch>`. The `pre-merge-commit` hook runs `task check:fast` and is silent on success, so a successful merge has already run it; do not rerun it.
3. In the integration worktree, run the targeted tests for the area the ticket changed, such as `cargo nextest run --locked --test <target>` or `cargo nextest run --locked <filter>`.

Keep commits local.

Report: merge result, targeted test results, and open problems or decisions.
