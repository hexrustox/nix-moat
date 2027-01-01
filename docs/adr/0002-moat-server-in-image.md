# Moat server in the moat image

> **Image freshness clauses superseded by ADR-0013:** The **moat image** identity is part of the **container fingerprint**, so **moat image** and server updates recreate the container automatically, discarding container state while preserving a valid cache, instead of requiring **manual teardown**. The server-in-image decision still applies.

The **moat server** is supplied by the **moat image**, alongside the **moat launcher** and nix-moat's other binaries, rather than by the project's **moat devshell**. After restoring or generating the **moat devshell cache** and sourcing the devshell environment, the launcher executes the image-owned server directly and never resolves it from the devshell `PATH`. The project owns the complete **moat devshell** definition; `mkMoat` does not construct it or supply its packages or hook. Keeping the server in the image keeps infrastructure aligned with the launcher and prevents a project devshell from shadowing it, at the cost that image and server changes take effect only after **manual teardown**.

## Considered Options

- **Keep constructing the moat devshell in `mkMoat`.** Rejected because projects need to choose their own devshell tooling and composition.
- **Resolve the server from the devshell `PATH`, or supply it only from the devshell.** Rejected because the server is nix-moat infrastructure that a project must not be required to provide or able to shadow.
- **Include the image in automatic container recreation.** Rejected because image changes would discard container state on every rebuild and reopen ADR 0001's freshness boundary.

## Consequences

- Updating nix-moat or the **moat server** leaves an existing **moat container** on its old **moat image** until **manual teardown**; deleting the cache no longer changes the server executable.
- The project owns its **moat devshell** end to end, while the server stays aligned with the launcher in the image.
- Existing cache entries remain valid because the launcher ignores any devshell-provided server on `PATH`.
