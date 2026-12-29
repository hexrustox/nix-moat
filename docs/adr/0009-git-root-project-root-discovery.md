# Git-root project-root discovery for host devshell entry

When entering a **host devshell**, `moat-ctl shell-hook` discovers the **project root** by canonicalizing the current directory, running `git rev-parse --show-toplevel` from that directory, and canonicalizing the reported root. The git repository root always wins when it is found, even when the repository root has no `flake.nix` or a subdirectory contains its own flake, and standard git worktree and submodule semantics determine the root. On any git failure—including a missing `git` executable, spawn failure, nonzero exit, or unusable output—discovery falls back to the nearest ancestor directory containing `flake.nix`, searched upward from the canonical current directory. When neither method finds a root, the structured failure names the searched directory and both discovery attempts. The resulting **project root** is always a canonical absolute path with symlinks resolved.

Project-root discovery happens only for `moat-ctl shell-hook`. Management commands do not rediscover or derive identity: `start`, `status`, and `restart` require the exported `__NIX_MOAT_PROJECT_ROOT` and `__NIX_MOAT_CONTAINER` values, while `stop`, `teardown`, and `log` require only the exported `__NIX_MOAT_CONTAINER` and ignore the project root. `shell-hook` requires `__NIX_MOAT_CTL_CONFIG` and ignores inherited identity values so nested **host devshell** entry targets the current project.

## Considered Options

- **Continue using the nearest ancestor containing `flake.nix`.** Rejected because a nested flake inside a git repository would override the repository checkout as the **project root**, changing the **project id**, **moat container** name, and mounted path based on where the user ran the command.
- **Scan ancestor directories manually for `.git` instead of invoking git.** Rejected because `git rev-parse --show-toplevel` already defines the correct semantics for worktrees and submodules and avoids duplicating git's repository discovery rules.
- **Require a git repository and fail outside git.** Rejected because non-git flake projects use the existing nearest-flake lookup and must continue to work.
- **Require a `flake.nix` at the git repository root.** Rejected because the repository still defines the project's identity when its flake lives in a subdirectory or the repository is used without a root flake.
- **Do not fall back when git is missing or fails.** Rejected because discovery should remain robust outside git and when the `git` executable is unavailable or returns an error.

## Consequences

- A git repository checkout is the **project root** even when it contains nested flakes or lacks a root `flake.nix`; non-git projects keep nearest-ancestor `flake.nix` discovery.
- Each git worktree and submodule checkout uses the root reported by standard git semantics, and canonicalization keeps container naming and mounted paths stable across symlinked working directories.
- Missing-root failures identify the searched directory and both attempted discovery methods, making layout problems diagnosable.
- Only **host devshell** entry performs discovery; management commands target the exported **project identity** instead of silently discovering a different project root or deriving a different container.
