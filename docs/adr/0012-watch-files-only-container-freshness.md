# Moat container freshness depends only on watch files

> **Superseded by ADR-0013:** **Moat container** freshness now depends on the **container fingerprint** (**moat image** identity and **Podman creation options**), while **watch files** drive **moat devshell cache** and running **moat server** environment freshness. Old containers without the new label are still recreated once naturally.

Entering a **host devshell** replaces a project's **moat container** only when its **moat devshell fingerprint** no longer matches the `nix-moat.devshell-fingerprint` label, which is derived from the existence and content of the **watch files**. **Podman creation options** are not a freshness input: changing them, the **moat image**, or nix-moat itself requires **manual teardown**. The **moat devshell cache** remains keyed by the **moat devshell fingerprint**, independent of container freshness. Existing containers carrying the previous `nix-moat.moat-devshell-fingerprint` label or a `nix-moat.options-fingerprint` label are stale under the current label and are recreated once naturally, without a compatibility fallback. Only the container label is renamed; the cache metadata key, launcher configuration field, and **moat devshell fingerprint** concept keep their existing names. This supersedes the freshness clauses of ADR-0001 and the options-fingerprint consequences of ADR-0011.

## Considered Options

- **Keep an options fingerprint for Podman creation options.** Rejected in favor of a single freshness input: **watch files** are the only project inputs whose changes automatically recreate the container.
- **Detect Podman creation option changes through another mechanism.** Rejected because freshness should depend solely on **watch files**; option changes are infrequent and **manual teardown** is the explicit refresh path.
- **Accept both the previous and renamed fingerprint labels.** Rejected because legacy labels already require one-time container recreation, and a compatibility fallback would preserve two freshness contracts.
- **Rename the cache metadata key, launcher configuration field, or domain term with the label.** Rejected because they identify the **moat devshell fingerprint** independently of the namespaced container label, and renaming the cache key would invalidate every existing **moat devshell cache**.

## Consequences

- **Moat container** recreation and `moat-ctl status` freshness depend only on the hash of **watch files**; an empty **watch files** list still makes the container always stale.
- The **moat container** never receives an options fingerprint label, and no options fingerprint is computed or inspected.
- Changing **Podman creation options** takes effect only after **manual teardown**, like changes to the **moat image** or nix-moat itself; the valid **moat devshell cache** is preserved.
- Containers created before this change with the previous fingerprint label or an options label are recreated once naturally on the next entry.
