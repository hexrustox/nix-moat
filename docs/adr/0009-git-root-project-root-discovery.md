# Git-root project-root discovery for host devshell entry

When entering a **host devshell**, `moat-ctl shell-hook` discovers the **project root** by canonicalizing the current directory, asking `git rev-parse --show-toplevel` for the repository root, and canonicalizing the result. The git repository root always wins when found, even if it has no `flake.nix` or a subdirectory has its own flake, and standard git worktree and submodule semantics determine the root. If git is unavailable or fails, discovery falls back to the nearest ancestor containing `flake.nix`; if neither method finds a root, the failure names the searched directory and both attempts. The root is always a canonical absolute path with symlinks resolved. Only host devshell entry discovers the root; management commands rely on the exported **project identity**, and `shell-hook` ignores inherited identity values so nested entry targets the current project.

## Considered Options

- **Continue using only the nearest ancestor containing `flake.nix`.** Rejected because a nested flake inside a repository would change the **project id**, **moat container** name, and mounted path based on where a command runs.
- **Scan ancestor directories manually for `.git`.** Rejected because `git rev-parse --show-toplevel` already defines worktree and submodule semantics.
- **Require a git repository or require a root `flake.nix`.** Rejected because non-git flake projects must keep working, and a repository still defines project identity when its flake lives in a subdirectory.
- **Do not fall back when git is missing or fails.** Rejected because discovery should remain robust outside git and when the executable is unavailable.

## Consequences

- A git checkout is the **project root** even with nested flakes or no root flake; non-git projects keep nearest-ancestor `flake.nix` discovery.
- Each git worktree and submodule checkout uses standard git semantics, and canonical paths keep container naming and mounts stable across symlinked working directories.
- Missing-root failures identify the searched directory and both attempted discovery methods.
