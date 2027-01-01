# Project-root-relative paths in Podman creation options

> **Freshness clauses superseded by ADR-0013:** The **options fingerprint** is replaced by the **container fingerprint**, which hashes the **moat image** identity together with the verbatim **Podman creation options** in configured order. The path-resolution decisions below still apply.

Relative host paths in **Podman creation options** resolve from the **project root**. `moat-ctl` runs `podman create` with the **project root** as its working directory, so Podman itself interprets relative paths across every creation option and syntax, such as env and label files, volumes, mounts, and secrets, without nix-moat parsing or rewriting option values. Podman creation options stay verbatim and in configured order, and the **options fingerprint** remains derived from those verbatim configured strings; equivalent relative and absolute spellings are not normalized. Absolute host paths and container-side paths are unaffected, and a relative path containing `..` may resolve outside the **project root**. Only `podman create` uses this working directory; path validity is left to Podman.

## Considered Options

- **Parse path-bearing creation options and rewrite relative values to absolute paths.** Rejected because it duplicates Podman's option grammar, misses flags and syntaxes over time, and changes the configured option strings used for forwarding and the **options fingerprint**.
- **Resolve relative paths from the `moat-ctl` invocation working directory.** Rejected because container creation would depend on whether the **host devshell** was entered or a lifecycle command was run from the **project root** or a subdirectory.
- **Reject relative paths that escape the project root with `..`.** Rejected because absolute paths outside the **project root** are already allowed; the **project root** is the base for relative paths, not a confinement boundary.
- **Normalize equivalent relative and absolute spellings before fingerprinting.** Rejected because it requires the same option parsing and changes the **options fingerprint** contract from configured options in order.

## Consequences

- Relative host paths in **Podman creation options** resolve consistently from the **project root**, including paths containing `..`.
- **Podman creation options** are forwarded verbatim and the **options fingerprint** hashes the configured strings verbatim, so changing between equivalent relative and absolute spellings recreates the container.
- Container-side option values and absolute host paths keep their existing meaning, and invalid paths fail through Podman.
- Because the **project root** working directory is invisible in `podman create` arguments, tests must observe Podman's working directory to prevent it from being removed.
