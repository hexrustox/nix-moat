# Moat server in the moat image

The **moat server** is supplied by the **moat image**, not by the **moat devshell**. The image copies both `/bin/moat-launcher` and `/bin/moat-server` into its root. After restoring or generating the **moat devshell cache** and sourcing the **moat devshell** environment, the **moat launcher** executes the image-owned **moat server** with that environment, including the devshell `shellHook`'s effects. The launcher does not resolve the **moat server** from the devshell `PATH`.

The project owns the complete **moat devshell** definition and exposes it as `devShells.<system>.<moat devshell name>`. `mkMoat` no longer constructs that shell or accepts `moatPackages` and `moatShellHook`; those concerns belong to the project's own devshell. It still takes the configured **moat devshell name** so the **moat launcher** evaluates the matching output.

The **moat server** remains in the **binaries layer** alongside the other nix-moat binaries. Existing **moat devshell cache** entries remain format version 3: environment scripts that still place a devshell-provided `moat-server` on `PATH` remain valid because the launcher ignores that entry and executes the image-owned server.

## Considered Options

- **Keep constructing the moat devshell in `mkMoat`.** Rejected because projects could not freely choose their own devshell tooling and composition while still using nix-moat.
- **Resolve `moat-server` from the devshell `PATH`.** Rejected because the server is nix-moat infrastructure, so the project devshell should neither be required to provide it nor able to shadow it.
- **Keep the server only in the devshell and add image support for other tools.** Rejected because it keeps server delivery tied to cache regeneration rather than the container's image.
- **Include the image in automatic container recreation.** Rejected because that is a separate lifecycle change that would discard container state on every image rebuild; existing **manual teardown** semantics remain.

## Consequences

- Updating nix-moat updates the host-side client and lifecycle tools, but an existing **moat container** keeps its old **moat image** and **moat server** until **manual teardown**. Deleting the **moat devshell cache** no longer changes the server executable.
- Changes to the **moat image**, including **moat server** changes, require **manual teardown** to take effect.
- A project owns its **moat devshell** end to end, including its packages, hooks, and shell constructor, while the **moat server** stays aligned with the **moat launcher** in the image.
- The **moat launcher** validates the sourced environment without requiring a `moat-server` executable from it. A missing image-owned server fails when the launcher executes it, and deleting the cache cannot repair that failure.
