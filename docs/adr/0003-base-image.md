# Base image for the moat image

> **Image freshness clauses superseded by ADR-0013:** **Moat image** changes, including **base image** changes, now change the **container fingerprint** and recreate the container automatically rather than requiring **manual teardown**; a valid **moat devshell cache** is preserved. The base image construction decisions still apply.

`mkMoat` accepts an optional **base image** — a Nix derivation or a single-image Linux Docker archive, never a registry reference — beneath nix-moat's managed layer, while still returning the resulting **moat image**. Base configuration is ignored except `Env`, which is sanitized so nix-moat-owned values win: non-colliding entries are preserved, a non-empty `HOME` is inherited with `/root` as fallback, a non-empty `PATH` has `/bin` prepended with any existing literal `/bin` components removed while preserving all other components verbatim, and `SSL_CERT_FILE` is always managed. The base image's Nix store and validity database are not merged, so its files cannot shadow or corrupt managed Nix infrastructure. Sanitization happens in a dedicated build-time derivation to keep evaluation pure and deterministic rather than using import-from-derivation; the **base image** is a dependency of the **moat image**, and existing container realization and loading need no separate step. Base image changes rebuild the **moat image**, but images are not freshness inputs, so an existing **moat container** changes only after **manual teardown**.

## Considered Options

- **Pull a registry image reference at container creation.** Rejected because it relies on unpinned runtime pulls and network access.
- **Accept multi-image archives, other OCI layouts, or cross-architecture images.** Rejected because base selection would be ambiguous and unsupported inputs would fail unpredictably; target-architecture matching is a required but unvalidated precondition.
- **Merge base configuration fields such as `Cmd`, `Entrypoint`, `WorkingDir`, `User`, or tags.** Rejected because the container must always run nix-moat's managed launcher and image identity.
- **Merge the base Nix store and validity database.** Rejected because store collisions and stale validity entries could silently corrupt the managed store.
- **Inspect the base archive at evaluation time.** Rejected because it requires import-from-derivation; build-time sanitization keeps evaluation pure.
- **Use base `Env` unsanitized.** Rejected because colliding keys such as `SSL_CERT_FILE` would override managed values.
- **Recreate the container automatically on image changes, expose `image` on `mkPackages`, or return the base image from `mkMoat`.** Rejected because image changes reopen ADR 0001's freshness boundary, and callers expect the returned derivation to be the resulting **moat image**.

## Consequences

- Base filesystem content is visible only where nix-moat does not manage a path; managed files shadow base files.
- Changing the **base image** changes the **moat image** and its tag, but an existing container keeps its old image until **manual teardown**, which preserves a valid cache.
- Sanitization adds build work and a store copy of the archive, and target-architecture compatibility remains the project's responsibility.
