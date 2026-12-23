# Automatic moat container recreation

Entering a **host devshell** automatically replaces a project's **moat container** when its **watch-files fingerprint** or **options fingerprint** no longer matches the container's labels. The two-fingerprint model tracks independent sources of staleness: the **watch-files fingerprint** covers the existence and content of **watch files**, while the **options fingerprint** covers the ordered **Podman creation options**. When either label is missing or mismatches, nix-moat stops the container if running, removes it, and creates and starts a fresh container with the current image and options. This lets changes to **watch files** or **Podman creation options** take effect without **manual teardown**, at the deliberate cost of discarding the previous container's state.

## Considered Options

- **Keep manual teardown as the only refresh mechanism.** Rejected because routine changes to lockfiles or Podman configuration would otherwise require remembering to destroy the container manually.
- **Watch the whole project tree or other inputs automatically.** Rejected because ordinary source edits should not discard container state; projects opt in by listing specific **watch files**.
- **Use a single combined fingerprint.** Rejected so each source of staleness is tracked independently and containers with either label missing are treated as stale.
- **Treat watch-file order or exact duplicates as significant.** Rejected because ordering and exact duplicate path strings do not change which files and contents are watched; paths are sorted by raw bytes and exact duplicates are removed, while `./a` and `a` remain distinct paths.
- **Sort or deduplicate Podman creation options.** Rejected because Podman option order can change behavior, so options are hashed in configured order and reordering triggers recreation.
- **Allow `--name`, `--rm`, and `--replace`.** Rejected, including `--flag=value` forms, because they conflict with nix-moat's managed container identity, persistence, and stop-remove-recreate flow.

## Consequences

- Automatic recreation discards all previous **moat container** state, including installed tools, generated files, and runtime caches. Projects that need to preserve state should avoid watching frequently changing files or changing options unnecessarily.
- Freshness only covers **watch files** and **Podman creation options**. Changes to the **moat image**, **moat devshell**, `flake.lock` or other inputs unless watched, or nix-moat itself are not detected; **manual teardown** remains the escape hatch for those changes.
- Image realization and loading happen only when the container does not exist or is stale; reusing or starting a current container avoids image work.
- Existing `nix-moat-<project id>` containers from the previous naming scheme are left untouched rather than migrated, renamed, or removed.
- Containers created before fingerprint labels existed have missing labels and are therefore recreated on the next **host devshell** entry.
