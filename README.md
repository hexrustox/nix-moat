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

The moat devshell must be exposed as `devShells.<system>.moat`: a new container starts `/bin/moat-launcher --watch-files-fingerprint <watch-files fingerprint>`, and the launcher either restores the **moat devshell cache** under `.nix-moat/` or evaluates `.#moat` with `nix print-dev-env` before sourcing the environment and starting `moat-server`. The host devshell can use any output name.

### Configuration options

`watchFiles` is a list of project-root-relative paths whose content and existence determine whether the moat container is current and whether the **moat devshell cache** applies:

- Absolute paths and paths that lexically escape the project root via `..` are rejected with a clear error. `./a` and `a` remain distinct path strings.
- Missing files and broken symlinks are allowed and contribute an existence value of `0`, so their later creation or removal makes the container stale. Symlinks are followed and their target's content is fingerprinted.
- Directories, non-regular files, and unreadable paths fail setup clearly.
- Watch-file order and exact duplicate path strings are ignored: paths are sorted by raw bytes and exact duplicates are removed before fingerprinting. Only path, existence, and content are fingerprinted, not metadata such as permissions or timestamps.

`podmanCreateOptions` is a list of extra Podman options for container creation. Each element is exactly one argv token and is passed directly to Podman without shell splitting, so values containing spaces stay intact. Options are forwarded verbatim in configured order without sorting or deduplication, and their order is part of the fingerprint. The options `--name`, `--rm`, and `--replace` are rejected, including `--flag=value` forms, because nix-moat manages container identity, persistence, and replacement; all other Podman create options are allowed.

The nix-moat flake also exposes `packages.<system>.moat`, `packages.<system>.moat-launcher`, `packages.<system>.moat-server`, `packages.<system>.moat-ctl`, and `packages.<system>.image` for `x86_64-linux`. Its own development devshell is host-only.

`moat-ctl` owns the managed host devshell lifecycle. It is included in every project's host devshell alongside the moat client and can also be run directly with `--image-ref`, `--image-path`, `--image-drv`, repeated `--watch-file` arguments, and repeated `--podman-create-option` arguments. On success it prints safely shell-quoted `export NIX_MOAT_PROJECT_ROOT=...` and `export NIX_MOAT_CONTAINER=...` assignments; the generated shell hook evaluates them only after `moat-ctl` succeeds. It passes the current **watch-files fingerprint** to each newly created container so the **moat launcher** can compare it with the cache metadata. `moat-ctl` never reads or modifies `.nix-moat/`. On failure it reports `nix-moat:`-prefixed errors on stderr and exits non-zero, which fails host devshell setup.

## Host devshell behavior

Entering the host devshell:

- Finds the canonical project root by walking upward from the current directory to the nearest `flake.nix`, resolving symlinks. It fails clearly if no `flake.nix` exists.
- Computes the project id as the first 12 hexadecimal characters of the SHA-256 digest of that canonical path. The moat container is named `nix-moat-<sanitized-basename>-<project id>`. Basename sanitization preserves ASCII letters, digits, `_`, `.`, and `-`, replaces other characters with `-`, trims leading non-alphanumeric characters, and falls back to `project` when nothing remains.
- Exports:
  - `NIX_MOAT_PROJECT_ROOT` — the canonical project root.
  - `NIX_MOAT_CONTAINER` — the moat container name.
- Computes the **watch-files fingerprint** and **options fingerprint** as full 64-character lowercase SHA-256 hex digests. Each created container carries them in the labels `nix-moat.watch-files-fingerprint` and `nix-moat.options-fingerprint`, and receives the **watch-files fingerprint** as the launcher argument `--watch-files-fingerprint`.
- Inspects an existing moat container's running state and both labels. If both labels are present and match the current fingerprints, a running container is left untouched and a stopped container is started, without realizing or loading the image. If the container does not exist, or either label is missing, empty, or mismatches, it stops the container if it is running, removes it, realizes and loads the pinned image, creates a fresh container with the current options and labels, and starts it. Stop and removal are checked separately; a failure aborts before creation. Automatic recreation discards the previous container's state but preserves `.nix-moat/`, including the **moat devshell cache**.
- Requires the system `podman` executable on `PATH` (nix-moat does not bundle Podman) and the host `nix-store` executable when creating or recreating a container. It reports clear `nix-moat:`-prefixed errors and fails setup if Podman, `nix-store`, image realization, image loading, inspection, stopping, removal, creation, or starting fails.
- Creates containers with Podman `create` in this argument order: managed base flags `--name <container> --init --workdir <project root> --volume <project root>:<project root>:rw`; consumer `podmanCreateOptions` verbatim in configured order; managed `--label` flags for both fingerprints; then the image reference and `/bin/moat-launcher --watch-files-fingerprint <watch-files fingerprint>`. Consumer options can override configurable base settings where Podman allows it, but the managed labels and image reference come after them so consumer options cannot shadow them. Containers are created without `--rm`; unless overridden by `podmanCreateOptions`, they use default rootless user-namespace mapping and default rootless outbound networking, with no host networking and no published ports.
- Returns once Podman accepts the image-realize/load/create/start operations; it does not wait for the moat server to become ready.
- Never creates, modifies, or inspects `.nix-moat/`. Inside the container, the **moat launcher** owns the **moat devshell cache** under that directory and the **moat server** owns its socket.
- Does not modify existing containers whose labels still match; they keep their original command until **manual teardown** creates a fresh container. Containers with missing or mismatched labels are recreated automatically with the launcher command.
- Does not remove, rename, or migrate old-name `nix-moat-<project id>` containers; they are left untouched.

The optional `hostShellHook` runs after this managed setup, with `NIX_MOAT_*` available and the container requested to start.

The moat devshell includes the moat server and `moatPackages`. Its `moatShellHook` runs before `moat-server` starts, so environment variables and setup it exports are inherited by the server and every child command. The launcher obtains the environment from the cached environment script or by regenerating it with `nix print-dev-env` from the project root, then sources it and replaces itself with `moat-server`; sourcing the script runs `moatShellHook` once on every server start, including cache hits.

## Running commands

From the host devshell, `moat COMMAND [ARGS...]` forwards the command to the moat server. The client only forwards argv; child stdin is `/dev/null`, output and exit information appear in the container logs, and the client exits 0 after delivery even when the command fails. Inspect logs with:

```sh
podman logs "$NIX_MOAT_CONTAINER"
```

## Lifecycle and manual teardown

The moat container persists across host devshell entries. On each entry, nix-moat compares the container's **watch-files fingerprint** and **options fingerprint** labels against the current configuration. If both match, the container is reused, starting it when stopped. If either is missing or mismatches, the container is stopped if running, removed, recreated from the pinned image and current options, and started. Automatic recreation discards the previous moat container's state, including installed tools, generated files, and other runtime changes, but preserves `.nix-moat/` and its **moat devshell cache**.

Automatic container freshness covers only the content and existence of `watchFiles` and the ordered `podmanCreateOptions` list. Reordering `watchFiles` or duplicating exact path strings does not trigger recreation; reordering `podmanCreateOptions` does. An options-only change recreates the container while preserving a valid cached **moat devshell** environment because the **watch-files fingerprint** is unchanged. Changes not captured by either container fingerprint—such as changes to the **moat image** or nix-moat itself—still require manual teardown. Existing containers created before the launcher was introduced keep their original start command until manual teardown replaces them.

### Moat devshell cache

The **moat launcher** owns the project-scoped **moat devshell cache** inside the container. It maintains the cache files under `.nix-moat/`: the generated environment script, closure path list, profile export, profile GC root, and metadata recording the format version, the **watch-files fingerprint** that produced the cache, the profile target, and integrity checksums. Both the launcher and the **moat server** ensure the private directory and its self-ignoring `.gitignore` (`*`) exist; the **moat server** owns `.nix-moat/server.sock`. `moat-ctl` never reads or modifies `.nix-moat/`.

On each container start, the launcher checks that the cache format is compatible, that its metadata records the **watch-files fingerprint** passed when the container was created, and that the cache files are present, parseable, and intact. On a cache hit it reuses the cached environment without invoking `nix print-dev-env`:

- Missing Nix store closure paths are restored with `nix-store --realise` through the container's configured substituters.
- A missing profile target is restored with `nix-store --import` from the cached profile export.
- The profile GC root under `.nix-moat/` is re-registered when needed, so garbage collection cannot remove the environment in a fresh container.
- When every closure path, the profile target, and the GC root are already present and current, no Nix store work is performed.

The launcher then sources the environment script in bash and replaces itself with `moat-server`. Sourcing the script runs `moatShellHook` once on every start, including cache hits.

If the cache is missing, malformed, corrupt, from an incompatible format version, or has a mismatched **watch-files fingerprint**, or if restoring its closure paths, profile, or GC root fails, the launcher falls back to regeneration. It runs `nix print-dev-env` for `.#moat` from the project root using the **moat image**'s Nix configuration, stages the environment script, closure list, profile export, and metadata, registers the profile GC root, and publishes the new cache with metadata last so an interrupted generation cannot appear valid. A failed generation exits non-zero and does not start `moat-server`.

Cache identity covers the **watch-files fingerprint**, cache format version, and cache integrity. Changing only the **moat image** or nix-moat version leaves a compatible cache intact; an incompatible format version triggers regeneration automatically. Freshness is not recomputed inside the launcher: a manually started container uses the fingerprint recorded when that container was created, while `moat-ctl` remains responsible for checking freshness on each host devshell entry.

Restoration in a fresh container is best effort through configured substituters. Locally built **moat packages**—and any other locally built package in the **moat devshell** closure, including nix-moat's `moat-server` when it is not available from a substituter—may not be restorable, so `nix-store --realise` can fail and trigger regeneration with `nix print-dev-env` instead of a cache hit. Guaranteeing evaluation-free restoration for locally built packages is out of scope because nix-moat does not persist a project-scoped Nix store.

To discard and recreate the moat container manually from the host devshell and re-enter the host devshell:

```sh
podman rm -f "$NIX_MOAT_CONTAINER"
```

Manual teardown removes only the moat container and preserves the **moat devshell cache** under `.nix-moat/`. The next host devshell entry creates a fresh container; if the **watch-files fingerprint** is unchanged, the launcher restores the cached environment without refreshing the **moat devshell**, subject to the locally built packages limitation above. Manual teardown therefore does not force a **moat devshell** refresh.

To force a **moat devshell** refresh for changes not covered by `watchFiles`, delete the cache under `.nix-moat/` from the project root and start the server again (for example, stop the container before exiting and re-entering the host devshell):

```sh
podman stop "$NIX_MOAT_CONTAINER"
rm -rf .nix-moat
exit
nix develop
```

The launcher recreates the cache and starts the server with a freshly generated environment. Deleting cache files while `moat-server` is running does not disturb the running process; the next server start validates what remains and regenerates or repairs the cache as needed.

Old-name `nix-moat-<project id>` containers are not migrated, renamed, or removed by nix-moat. Remove them manually if you want to clean them up.

Removing the container does not remove `.nix-moat/`. Leave it in place to preserve the cache: the launcher ensures the directory and its `.gitignore`, and the next moat server start cleans up the stale socket.

For non-git or path flakes, exclude `.nix-moat/` from Nix source copies so the cache and socket are not copied into the Nix store.

## Testing

The default Rust test pass runs the compiled client, server, launcher, and `moat-ctl` integration tests without Nix, Podman, or `nix-store`:

```sh
cargo test --locked
```

The launcher tests run the compiled executable in temporary project roots with fake `nix`, `nix-store`, and `moat-server` executables on `PATH`. The `moat-ctl` tests run the compiled executable in temporary project roots with fake `podman` and `nix-store` executables on `PATH`.

### Manual full-container smoke

Run this from a disposable consuming project directory whose `mkMoat` call includes `watchFiles = [ "watch-me.txt" ]` and a `watch-me.txt` file in the project root. Start with no `podmanCreateOptions`, no `moatShellHook`, and no locally built package in `moatPackages`. After each `nix develop`, wait for the moat server to become ready before running `moat` or inspecting the cache created under `.nix-moat/`.

1. Enter the host devshell for the first time and confirm the moat container, its name, its launcher command, both fingerprint labels, and the generated `.nix-moat/` cache:
   ```sh
   nix develop
   echo "$NIX_MOAT_CONTAINER"
   podman ps --filter "name=$NIX_MOAT_CONTAINER"
   podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{.Config.Cmd}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{index .Config.Labels "nix-moat.watch-files-fingerprint"}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{index .Config.Labels "nix-moat.options-fingerprint"}}' "$NIX_MOAT_CONTAINER"
   ls -la .nix-moat
   grep '^watch-files-fingerprint=' .nix-moat/metadata
   stat -c '%i %Y' .nix-moat/metadata
   ```
   The container name should be `nix-moat-<sanitized-basename>-<project id>`, its command should use `/bin/moat-launcher` with `--watch-files-fingerprint`, and `.nix-moat/` should contain the cache files plus the server socket. Record the container ID, both labels, the metadata fingerprint, and the metadata inode and modification time shown by `stat`.
2. Invoke a command from the host devshell and check the container logs:
   ```sh
   moat sh -c 'pwd; echo smoke'
   podman logs "$NIX_MOAT_CONTAINER"
   ```
   The command output and the moat server's command/exit log lines should appear in the logs.
3. Stop the container, exit, and re-enter the host devshell to confirm a matching stopped container is started and the cache is reused:
   ```sh
   podman stop "$NIX_MOAT_CONTAINER"
   exit
   nix develop
   podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
   stat -c '%i %Y' .nix-moat/metadata
   moat sh -c 'pwd; echo smoke-cache-hit'
   podman logs "$NIX_MOAT_CONTAINER"
   ```
   The container ID and metadata inode/modification time should match step 1, and the command should still work, confirming a cache hit without regeneration.
4. Change `watch-me.txt`, exit, and re-enter the host devshell to confirm automatic watch-file recreation and cache invalidation:
   ```sh
   echo changed >> watch-me.txt
   exit
   nix develop
   podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{index .Config.Labels "nix-moat.watch-files-fingerprint"}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{index .Config.Labels "nix-moat.options-fingerprint"}}' "$NIX_MOAT_CONTAINER"
   ls -la .nix-moat
   grep '^watch-files-fingerprint=' .nix-moat/metadata
   stat -c '%i %Y' .nix-moat/metadata
   moat sh -c 'pwd; echo smoke-after-watch-recreate'
   podman logs "$NIX_MOAT_CONTAINER"
   ```
   The container ID, watch-files label, metadata fingerprint, and metadata inode/modification time should differ from step 3, the options label should be unchanged, `.nix-moat/` should still exist, and the command should still work. Record the new container ID and metadata identity.
5. Add a Podman creation option (for example `"--env" "SMOKE=1"` to `podmanCreateOptions`), exit, and re-enter the host devshell to confirm automatic options recreation and cache behavior:
   ```sh
   exit
   nix develop
   podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{index .Config.Labels "nix-moat.options-fingerprint"}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{index .Config.Labels "nix-moat.watch-files-fingerprint"}}' "$NIX_MOAT_CONTAINER"
   podman inspect --format '{{.Config.Env}}' "$NIX_MOAT_CONTAINER"
   stat -c '%i %Y' .nix-moat/metadata
   moat sh -c 'pwd; echo smoke-after-options-recreate'
   podman logs "$NIX_MOAT_CONTAINER"
   ```
   The container ID and options label should change, the watch-files label should remain the same as in step 4, the environment should include `SMOKE=1`, and the command should still work. The metadata inode/modification time should remain the same as in step 4 when all closure paths are available from configured substituters; it may change if the launcher falls back to regeneration for locally built closure paths such as `moat-server`. Record the new container ID.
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
7. Tear down the moat container manually and confirm the cache is preserved:
   ```sh
   stat -c '%i %Y' .nix-moat/metadata
   podman rm -f "$NIX_MOAT_CONTAINER"
   test -f .nix-moat/metadata
   stat -c '%i %Y' .nix-moat/metadata
   ```
   Leave `.nix-moat/` in place; manual teardown removes only the container, so the metadata inode/modification time should be unchanged.
8. Exit the host devshell, re-enter it from the project directory, and confirm a fresh container uses the preserved cache:
   ```sh
   exit
   nix develop
   podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
   stat -c '%i %Y' .nix-moat/metadata
   moat sh -c 'pwd; echo smoke-after-manual-teardown'
   podman logs "$NIX_MOAT_CONTAINER"
   ```
   The new container ID should differ from the container ID recorded in step 5, and the command should still work. The metadata inode/modification time should still match step 7 when every closure path is restorable from configured substituters, confirming a fresh-container cache hit; if the closure includes locally built paths such as `moat-server`, the launcher may regenerate the cache instead and refresh the moat devshell through the documented fallback.
9. Add or change `moatShellHook` in the consuming project's `mkMoat` call without changing `watch-me.txt`, for example `moatShellHook = ''export SMOKE_HOOK=regenerated'';`. Stop the container, delete the cache under `.nix-moat/`, and re-enter the host devshell to confirm deleting the cache forces regeneration for a moat devshell change not covered by `watchFiles`:
   ```sh
   podman stop "$NIX_MOAT_CONTAINER"
   exit
   rm -rf .nix-moat
   nix develop
   podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
   stat -c '%i %Y' .nix-moat/metadata
   moat sh -c 'echo "hook=${SMOKE_HOOK:-unset}"'
   podman logs "$NIX_MOAT_CONTAINER"
   ```
   The container ID should stay the same because `watchFiles` and `podmanCreateOptions` did not change, the metadata inode/modification time should change because the cache was regenerated, and the logs should include `hook=regenerated`.
10. Add a locally built package to `moatPackages` without adding it to `watchFiles`, for example `localSmoke = pkgs.writeShellScriptBin "smoke-local-tool" ''echo local-smoke'';` with `moatPackages = [ localSmoke ];`. Prime the cache with that package by deleting `.nix-moat/` and restarting the existing container:
    ```sh
    podman stop "$NIX_MOAT_CONTAINER"
    exit
    rm -rf .nix-moat
    nix develop
    stat -c '%i %Y' .nix-moat/metadata
    moat smoke-local-tool
    podman logs "$NIX_MOAT_CONTAINER"
    ```
    The logs should include `local-smoke`. Record the cache metadata identity.
11. Tear down the container manually and re-enter the host devshell to confirm fallback to regeneration when realization fails for the locally built package:
    ```sh
    podman rm -f "$NIX_MOAT_CONTAINER"
    exit
    nix develop
    podman inspect --format '{{.Id}}' "$NIX_MOAT_CONTAINER"
    stat -c '%i %Y' .nix-moat/metadata
    moat smoke-local-tool
    podman logs "$NIX_MOAT_CONTAINER"
    ```
    The fresh container cannot substitute the locally built store path, so the launcher should fall back to `nix print-dev-env` and regenerate the cache: the metadata inode/modification time should change even though the watch-files fingerprint is unchanged, and `moat smoke-local-tool` should still succeed in the logs.
