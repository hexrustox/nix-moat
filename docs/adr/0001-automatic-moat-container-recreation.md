# Automatic moat container recreation

> **Freshness clauses superseded by ADR-0013:** Container recreation now depends only on the **container fingerprint** (**moat image** identity and **Podman creation options**), while **watch files** drive **moat devshell cache** and running **moat server** environment freshness. The container/cache separation, snapshot rules, and run-from-cache behavior below still apply.

Entering a **host devshell** automatically replaces a project's **moat container** when its **moat devshell fingerprint** or **options fingerprint** no longer matches the container's labels, so changes to **watch files** or **Podman creation options** take effect without **manual teardown**. Recreation discards container state while preserving the **moat devshell cache**, which the **moat launcher** owns and which is keyed by the **moat devshell fingerprint** rather than the container's lifetime. With no **watch files** there is no fingerprint, so the container is always stale and the cache always regenerates; the **moat devshell name** is only a selector and not a freshness input, so changing it requires both **manual teardown** and deleting the cache. On a cache miss, the launcher evaluates the **moat devshell** only from an **evaluation snapshot** whose fingerprint matches the authoritative one, failing closed on mismatch and never updating `flake.lock`; **manual teardown** removes only the container, so deleting the cache under `.nix-moat/` is the explicit refresh path for devshell changes not covered by **watch files**.

## Considered Options

- **Keep manual teardown as the only refresh mechanism.** Rejected because routine lockfile or Podman configuration changes should not require remembering to destroy the container.
- **Watch the whole project tree.** Rejected because ordinary source edits should not discard container state; projects opt in through specific **watch files**.
- **Treat empty `watchFiles` as a fingerprint, use one combined fingerprint, or include the devshell name.** Rejected because an empty fixed digest matches forever, the two staleness sources need independent tracking, and the selector is not a watched project input.
- **Treat watch-file order or duplicates as significant, or sort Podman options.** Rejected because watch-file order and duplicates do not change which inputs are watched, while Podman option order can change behavior and must be preserved.
- **Tie the cache to container lifetime, or allow `--name`, `--rm`, and `--replace`.** Rejected because container recreation and options-only changes should keep a valid cache, and those options conflict with nix-moat's managed container identity and persistence.

## Consequences

- Container recreation and **manual teardown** lose container state but preserve the cache; deleting the cache is required to refresh a **moat devshell** for changes not covered by **watch files**.
- Freshness covers **watch files** and **Podman creation options** only. Changes to the **moat image** or nix-moat itself need **manual teardown**, and a changed **moat devshell name** also needs cache deletion.
- A snapshot mismatch fails closed without evaluating the dev environment or starting the **moat server**, leaving the published cache untouched.
- Cache hits restore the saved environment without re-evaluating; if Nix store realization falls back, the launcher may regenerate instead of hitting the cache.
- Older containers and caches with missing or legacy labels and fingerprints are recreated or regenerated once naturally; no compatibility fallback or explicit migration is added.
