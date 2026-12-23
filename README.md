# nix-moat

nix-moat runs a project's Nix devshell tools inside a persistent, per-project rootless Podman container (the **moat container**). A project exposes a **host devshell** that starts the container and a **moat devshell** that runs the **moat server** inside it. The **moat client**, `moat`, forwards commands from the host devshell to the server.

## Usage

Add nix-moat as a flake input and call `nix-moat.lib.mkMoat` once. It takes `pkgs`, optional `hostPackages` and `moatPackages` lists, optional `hostShellHook`, `moatShellHook`, `watchFiles`, and `podmanCreateOptions` arguments, and returns `hostDevShell`, `moatDevShell`, and `image`:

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
        watchFiles = [ "flake.lock" ];
        podmanCreateOptions = [
          "--device"
          "/dev/dri"
          "--env"
          "SMOKE=1"
        ];
      };
    in
    {
      devShells.${system}.default = moat.hostDevShell;
      devShells.${system}.moat = moat.moatDevShell;
    };
}
```

`hostPackages`, `moatPackages`, `watchFiles`, and `podmanCreateOptions` default to empty lists; the shellHooks default to empty strings.

The moat devshell must be exposed as `devShells.<system>.moat`: the container starts the server with `nix develop .#moat --command moat-server` from the project root. The host devshell can use any output name.

### Configuration options

`watchFiles` is a list of project-root-relative paths whose content and existence determine whether the moat container is current:

- Absolute paths and paths that lexically escape the project root via `..` are rejected with a clear error. `./a` and `a` remain distinct path strings.
- Missing files and broken symlinks are allowed and contribute an existence value of `0`, so their later creation or removal makes the container stale. Symlinks are followed and their target's content is fingerprinted.
- Directories, non-regular files, and unreadable paths fail setup clearly.
- Watch-file order and exact duplicate path strings are ignored: paths are sorted by raw bytes and exact duplicates are removed before fingerprinting. Only path, existence, and content are fingerprinted, not metadata such as permissions or timestamps.

`podmanCreateOptions` is a list of extra Podman options for container creation. Each element is exactly one argv token and is passed directly to Podman without shell splitting, so values containing spaces stay intact. Options are forwarded verbatim in configured order without sorting or deduplication, and their order is part of the fingerprint. The options `--name`, `--rm`, and `--replace` are rejected, including `--flag=value` forms, because nix-moat manages container identity, persistence, and replacement; all other Podman create options are allowed.

The nix-moat flake also exposes `packages.<system>.moat`, `packages.<system>.moat-server`, `packages.<system>.moat-ctl`, and `packages.<system>.image` for `x86_64-linux`. Its own development devshell is host-only.

`moat-ctl` owns the managed host devshell lifecycle. It is included in every project's host devshell alongside the moat client and can also be run directly with `--image-ref`, `--image-path`, `--image-drv`, repeated `--watch-file` arguments, and repeated `--podman-create-option` arguments. On success it prints safely shell-quoted `export NIX_MOAT_PROJECT_ROOT=...` and `export NIX_MOAT_CONTAINER=...` assignments; the generated shell hook evaluates them only after `moat-ctl` succeeds. On failure it reports `nix-moat:`-prefixed errors on stderr and exits non-zero, which fails host devshell setup.

## Host devshell behavior

Entering the host devshell:

- Finds the canonical project root by walking upward from the current directory to the nearest `flake.nix`, resolving symlinks. It fails clearly if no `flake.nix` exists.
- Computes the project id as the first 12 hexadecimal characters of the SHA-256 digest of that canonical path. The moat container is named `nix-moat-<sanitized-basename>-<project id>`. Basename sanitization preserves ASCII letters, digits, `_`, `.`, and `-`, replaces other characters with `-`, trims leading non-alphanumeric characters, and falls back to `project` when nothing remains.
- Exports:
  - `NIX_MOAT_PROJECT_ROOT` — the canonical project root.
  - `NIX_MOAT_CONTAINER` — the moat container name.
- Computes the **watch-files fingerprint** and **options fingerprint** as full 64-character lowercase SHA-256 hex digests. Each created container carries them in the labels `nix-moat.watch-files-fingerprint` and `nix-moat.options-fingerprint`.
- Inspects an existing moat container's running state and both labels. If both labels are present and match the current fingerprints, a running container is left untouched and a stopped container is started, without realizing or loading the image. If the container does not exist, or either label is missing, empty, or mismatches, it stops the container if it is running, removes it, realizes and loads the pinned image, creates a fresh container with the current options and labels, and starts it. Stop and removal are checked separately; a failure aborts before creation. Automatic recreation discards the previous container's state.
- Requires the system `podman` executable on `PATH` (nix-moat does not bundle Podman) and the host `nix-store` executable when creating or recreating a container. It reports clear `nix-moat:`-prefixed errors and fails setup if Podman, `nix-store`, image realization, image loading, inspection, stopping, removal, creation, or starting fails.
- Creates containers with Podman `create` in this argument order: managed base flags `--name <container> --init --workdir <project root> --volume <project root>:<project root>:rw`; consumer `podmanCreateOptions` verbatim in configured order; managed `--label` flags for both fingerprints; then the image reference and `/bin/nix develop .#moat --command moat-server`. Consumer options can override configurable base settings where Podman allows it, but the managed labels and image reference come after them so consumer options cannot shadow them. Containers are created without `--rm`; unless overridden by `podmanCreateOptions`, they use default rootless user-namespace mapping and default rootless outbound networking, with no host networking and no published ports.
- Returns once Podman accepts the image-realize/load/create/start operations; it does not wait for the moat server to become ready.
- Never creates, modifies, or inspects `.nix-moat/`. That directory belongs to the moat server.
- Does not remove, rename, or migrate old-name `nix-moat-<project id>` containers; they are left untouched.

The optional `hostShellHook` runs after this managed setup, with `NIX_MOAT_*` available and the container requested to start.

The moat devshell includes the moat server and `moatPackages`. Its `moatShellHook` runs before `moat-server` starts, so environment variables and setup it exports are inherited by the server and every child command.

## Running commands

From the host devshell, `moat COMMAND [ARGS...]` forwards the command to the moat server. The client only forwards argv; child stdin is `/dev/null`, output and exit information appear in the container logs, and the client exits 0 after delivery even when the command fails. Inspect logs with:

```sh
podman logs "$NIX_MOAT_CONTAINER"
```

## Lifecycle and manual teardown

The moat container persists across host devshell entries. On each entry, nix-moat compares the container's **watch-files fingerprint** and **options fingerprint** labels against the current configuration. If both match, the container is reused, starting it when stopped. If either is missing or mismatches, the container is stopped if running, removed, recreated from the pinned image and current options, and started. Automatic recreation discards the previous moat container's state, including installed tools, generated files, and other runtime changes.

Automatic freshness covers only the content and existence of `watchFiles` and the ordered `podmanCreateOptions` list. Reordering `watchFiles` or duplicating exact path strings does not trigger recreation; reordering `podmanCreateOptions` does. Changes not captured by either fingerprint—such as changes to the moat image, the moat devshell, `flake.lock` or other inputs unless listed in `watchFiles`, or nix-moat itself—still require manual teardown.

To discard and recreate the moat manually from the host devshell and re-enter the host devshell:

```sh
podman rm -f "$NIX_MOAT_CONTAINER"
```

Old-name `nix-moat-<project id>` containers are not migrated, renamed, or removed by nix-moat. Remove them manually if you want to clean them up.

Removing the container does not remove `.nix-moat/`. Leave it in place: the next moat server start cleans up the stale socket and reuses or updates its self-ignoring `.gitignore` (`*`).

For non-git or path flakes, exclude `.nix-moat/` from Nix source copies so the socket is not copied into the Nix store.

## Testing

The default Rust test pass runs the compiled client, server, and `moat-ctl` integration tests without Nix, Podman, or `nix-store`:

```sh
cargo test --locked
```

The `moat-ctl` tests run the compiled executable in temporary project roots with fake `podman` and `nix-store` executables on `PATH`.

### Manual full-container smoke

Run this from a disposable consuming project directory whose `mkMoat` call includes `watchFiles = [ "watch-me.txt" ]` and a `watch-me.txt` file in the project root. Start with no `podmanCreateOptions` configured.

1. Enter the host devshell for the first time and confirm the moat container, its name and fingerprint labels, and `.nix-moat/` (which appears once the moat server starts):
   ```sh
   nix develop
   echo "$NIX_MOAT_CONTAINER"
   podman ps --filter "name=$NIX_MOAT_CONTAINER"
   podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{index .Config.Labels "nix-moat.watch-files-fingerprint"}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{index .Config.Labels "nix-moat.options-fingerprint"}}' "$NIX_MOAT_CONTAINER"
   ls -la .nix-moat
   ```
   The container name should be `nix-moat-<sanitized-basename>-<project id>`. Record the container ID and both labels.
2. Invoke a command from the host devshell and check the container logs:
   ```sh
   moat sh -c 'pwd; echo smoke'
   podman logs "$NIX_MOAT_CONTAINER"
   ```
   The command output and the moat server's command/exit log lines should appear in the logs.
3. Stop the container, exit, and re-enter the host devshell to confirm a matching stopped container is started without recreation:
   ```sh
   podman stop "$NIX_MOAT_CONTAINER"
   exit
   nix develop
   podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
   ```
   The container ID should match the one recorded in step 1.
4. Change `watch-me.txt`, exit, and re-enter the host devshell to confirm automatic watch-file recreation:
   ```sh
   echo changed >> watch-me.txt
   exit
   nix develop
   podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{index .Config.Labels "nix-moat.watch-files-fingerprint"}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{index .Config.Labels "nix-moat.options-fingerprint"}}' "$NIX_MOAT_CONTAINER"
   ls -la .nix-moat
   moat sh -c 'pwd; echo smoke-after-watch-recreate'
   ```
   The container ID and watch-files label should differ from step 1, the options label should be unchanged, `.nix-moat/` should still exist, and the command should still work.
5. Add a Podman creation option (for example `"--env" "SMOKE=1"` to `podmanCreateOptions`), exit, and re-enter the host devshell to confirm automatic options recreation:
   ```sh
   exit
   nix develop
   podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{index .Config.Labels "nix-moat.options-fingerprint"}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{.Config.Env}}' "$NIX_MOAT_CONTAINER"
   ```
   The container ID and options label should change, the watch-files label should remain the same as in step 4, and the environment should include `SMOKE=1`. Record the new container ID.
6. Confirm old-name containers are left untouched:
   ```sh
   old="nix-moat-$(printf '%s' "$NIX_MOAT_PROJECT_ROOT" | sha256sum | cut -c1-12)"
   podman create --name "$old" "$(podman inspect --format '{{.Image}}' "$NIX_MOAT_CONTAINER")"
   old_id="$(podman inspect --format '{{.Id}}' "$old")"
   exit
   nix develop
   test "$(podman inspect --format '{{.Id}}' "$old")" = "$old_id"
   test "$(podman inspect --format '{{.State.Running}}' "$old")" = "false"
   podman rm "$old"
   ```
   The old-name container should remain present, unchanged, and stopped; only the new-name container should be managed.
7. Tear down the moat container manually:
   ```sh
   podman rm -f "$NIX_MOAT_CONTAINER"
   ```
   Leave `.nix-moat/` in place; the next moat server start cleans up and reuses it.
8. Exit the host devshell, re-enter it from the project directory, and confirm a fresh container was created:
   ```sh
   exit
   nix develop
   podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
   moat sh -c 'pwd; echo smoke-after-manual-teardown'
   podman logs "$NIX_MOAT_CONTAINER"
   ```
   The new container ID should differ from the recreation container ID recorded in step 5.
