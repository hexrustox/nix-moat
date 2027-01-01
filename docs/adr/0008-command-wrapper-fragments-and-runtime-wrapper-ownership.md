# Command wrapper fragments and runtime wrapper ownership

> **Freshness and label clauses superseded by ADR-0013:** Container freshness now uses the **container fingerprint** label (**moat image** identity and **Podman creation options**) rather than **watch files**, while **watch files** continue to drive **moat devshell cache** freshness. The command-wrapper ownership and publication decisions still apply.

`mkMoat` returns the **moat image** plus two inert devshell fragments, `hostDevShell` and `moatDevShell`, and no longer constructs the **host devshell** or accepts host packages or a host hook. Projects merge the fragments into their own devshell definitions: `hostDevShell` contributes the built-in **moat client** and `moat-ctl` plus explicit **command wrapper** packages, while `moatDevShell` contributes the deduplicated packages behind bare `commandWrappers` entries and exposes their `bin` paths for the **moat launcher** to publish **runtime command wrappers**. An explicit wrapper spec creates an ordinary Nix host package that invokes `moat` via `PATH`; a bare package entry stays in the **moat devshell** and container store and never enters the host closure. The **moat launcher** owns the fixed `.nix-moat/command-wrapper-binaries/` directory and recreates it on every launch from the loaded **moat devshell** environment, skipping non-executables and collisions and failing startup on malformed input or filesystem errors; `moat-ctl` neither inspects package `bin` directories with `podman exec` nor publishes wrappers. Command-wrapper packages are not freshness inputs: explicit wrapper changes take effect on the next **host devshell** entry, while package changes follow normal cache rules for **moat devshell** changes not covered by **watch files**.

## Considered Options

- **Keep runtime generation in `moat-ctl shell-hook` with package inspection through `podman exec`.** Rejected because package outputs belong to the **moat devshell** environment, explicit wrappers can be ordinary Nix packages, and `moat-ctl` should not inspect container package outputs to discover commands.
- **Build or inspect all wrapper targets on the host, or have `moat-ctl` publish runtime wrappers.** Rejected because bare package outputs belong in the container store and the launcher already loads the devshell environment before starting the server.
- **Use content-addressed runtime wrapper directories or atomic publication for concurrent-shell isolation.** Rejected because the fixed shared directory and its replacement lifecycle are accepted to keep wrapper generation simple.
- **Prepend runtime wrappers ahead of built-ins or explicit wrappers, or filter wrapper names against collisions.** Rejected because built-ins and explicit wrappers take precedence and only `moat` and `moat-ctl` must be excluded to prevent a recursive client wrapper or hiding the lifecycle binary.
- **Deduplicate or reject duplicate explicit wrapper names.** Rejected because declaration order is a deterministic override mechanism.
- **Include command-wrapper packages or launcher environment details in fingerprints, labels, cache keys, or launcher configuration.** Rejected because freshness and cache validity cover only **watch files**.
- **Keep constructing host devshells in `mkMoat`.** Rejected because projects need a single source for host composition.

## Consequences

- Projects compose the fragments into their own devshell definitions; host `packages` and `shellHook` arguments are removed from `mkMoat`, and the **control configuration** no longer contains `commandWrappers`.
- Explicit wrappers are ordinary host packages with unchanged **moat client** behavior; bare package entries contribute runtime wrappers and stay out of the host closure.
- Runtime wrappers are recreated on every launcher start, including cache hits, and invalid launcher environment or filesystem failures prevent the server from starting.
- The fixed directory can be rewritten under older concurrent host shells and runtime wrappers can shadow same-named **host packages** and base commands, while built-ins and explicit wrappers take precedence and runtime wrappers for `moat` and `moat-ctl` are never created.
- Cache format, **manual teardown**, the **server-start handshake**, container labels, and the **moat image** are unchanged, and runtime wrapper publication adds no new **State messages** or protocol fields.
