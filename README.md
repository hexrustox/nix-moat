# nix-moat

nix-moat runs a project's Nix devshell tools inside a persistent, per-project rootless Podman container (the **moat container**). A project exposes a **host devshell** that starts the container and a **moat devshell** that runs the **moat server** inside it. The **moat client**, `moat`, forwards commands from the host devshell to the server.

## Usage

Add nix-moat as a flake input and call `nix-moat.lib.mkMoat` once. It takes `pkgs`, separate `hostPackages` and `moatPackages` lists, and optional `hostShellHook` and `moatShellHook` strings, and returns `hostDevShell`, `moatDevShell`, and `image`:

```nix
{
  inputs = {
    nix-moat.url = "github:hexrustox/nix-moat";
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
  };

  outputs =
    { nixpkgs, nix-moat, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      moat = nix-moat.lib.mkMoat {
        inherit pkgs;
        hostPackages = with pkgs; [ git ];
        moatPackages = with pkgs; [ hello ];
        hostShellHook = ''
          # Optional host-side hook. NIX_MOAT_* is already exported.
        '';
        moatShellHook = ''
          # Optional setup inherited by the moat server and its commands.
        '';
      };
    in
    {
      devShells.${system}.default = moat.hostDevShell;
      devShells.${system}.moat = moat.moatDevShell;
    };
}
```

The moat devshell must be exposed as `devShells.<system>.moat`: the container starts the server with `nix develop .#moat --command moat-server` from the project root. The host devshell can use any output name.

The nix-moat flake also exposes `packages.<system>.moat`, `packages.<system>.moat-server`, and `packages.<system>.image` for `x86_64-linux`. Its own development devshell is host-only.

## Host devshell behavior

Entering the host devshell:

- Finds the canonical project root by walking upward from the current directory to the nearest `flake.nix`, resolving symlinks. It fails clearly if no `flake.nix` exists.
- Computes the project id as the first 12 hexadecimal characters of the SHA-256 hash of that canonical path and exports:
  - `NIX_MOAT_PROJECT_ROOT` — the canonical project root.
  - `NIX_MOAT_CONTAINER` — the container name `nix-moat-<id>`.
- Requires the system `podman` executable on `PATH` (nix-moat does not bundle Podman) and reports a clear error if image realization, image loading, container creation, or container start fails. It uses the host `nix-store` executable to realize the pinned image only when creating a container.
- If the container is running, leaves it untouched and performs no image or container work. If it is stopped, starts it, preserving its state without loading or realizing the image. If it does not exist, realizes and loads the pinned image and creates and starts a detached container with Podman `--init`, without `--rm`, with its working directory at the canonical project root and only the project root bind-mounted read-write at the same absolute path. It uses default rootless user-namespace mapping and default rootless outbound networking, with no host networking and no published ports.
- Returns once Podman accepts the image-realize/load/create/start operations; it does not wait for the moat server to become ready.
- Never creates, modifies, or inspects `.nix-moat/`. That directory belongs to the moat server.

The optional `hostShellHook` runs after this managed setup, with `NIX_MOAT_*` available and the container requested to start.

The moat devshell includes the moat server and `moatPackages`. Its `moatShellHook` runs before `moat-server` starts, so environment variables and setup it exports are inherited by the server and every child command.

## Running commands

From the host devshell, `moat COMMAND [ARGS...]` forwards the command to the moat server. The client only forwards argv; child stdin is `/dev/null`, output and exit information appear in the container logs, and the client exits 0 after delivery even when the command fails. Inspect logs with:

```sh
podman logs "$NIX_MOAT_CONTAINER"
```

## Lifecycle and manual teardown

The moat container persists across host devshell entries. Existing containers are reused regardless of changes to the moat devshell, `flake.lock`, the image, or the nix-moat input; there is no automatic drift detection, readiness probe, or automatic teardown.

To discard and recreate the moat, remove the container manually from the host devshell and re-enter the host devshell:

```sh
podman rm -f "$NIX_MOAT_CONTAINER"
```

Changes to the moat devshell, `flake.lock`, the image, or nix-moat only take effect after that teardown and devshell re-entry.

Removing the container does not remove `.nix-moat/`. Leave it in place: the next moat server start cleans up the stale socket and reuses or updates its self-ignoring `.gitignore` (`*`).

For non-git or path flakes, exclude `.nix-moat/` from Nix source copies so the socket is not copied into the Nix store.

## Testing

The default Rust test pass runs the compiled client/server integration tests without Nix or Podman:

```sh
cargo test --locked
```

The rootless Podman end-to-end check is ignored by default because it needs real Nix, Git, `sha256sum`, network/substituters, and a working rootless Podman installation. Run it explicitly:

```sh
cargo test --test podman_e2e --locked -- --ignored --nocapture
```

It materializes a disposable fixture project and container, exercises the fixture host and moat devshells, image loading, container creation/reuse/restart, persistence of container-local state, drift requiring manual teardown, recreation, separate project roots, hooks, socket creation, and `moat` command forwarding, and removes the temporary projects and containers even on failure. It fails with a clear message when prerequisites are missing.

### Manual full-container smoke

Run this from a disposable consuming project directory:

1. Enter the host devshell for the first time and confirm the moat container exists and `.nix-moat/` appears once the moat server starts:
   ```sh
   nix develop
   podman ps --filter "name=$NIX_MOAT_CONTAINER"
   podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
   ls -la .nix-moat
   ```
   Record the container ID printed by `podman inspect`.
2. Invoke a command from the host devshell and check the container logs:
   ```sh
   moat sh -c 'pwd; echo smoke'
   podman logs "$NIX_MOAT_CONTAINER"
   ```
   The command output and the moat server's command/exit log lines should appear in the logs.
3. Tear down the moat container manually:
   ```sh
   podman rm -f "$NIX_MOAT_CONTAINER"
   ```
   Leave `.nix-moat/` in place; the next moat server start cleans up and reuses it.
4. Exit the host devshell, re-enter it from the project directory, and confirm a fresh container was created:
   ```sh
   exit
   nix develop
   podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
   moat sh -c 'pwd; echo smoke-after-recreate'
   podman logs "$NIX_MOAT_CONTAINER"
   ```
   The new container ID should differ from the one recorded in step 1.
