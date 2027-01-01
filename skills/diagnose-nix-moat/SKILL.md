---
name: diagnose-nix-moat
description: Diagnose a project's nix-moat setup when the host devshell lacks moat or moat-ctl, a moat container will not start or become ready, a launcher/cache/server step fails, a command or file inside the moat is missing or wrong, or a configuration change appears to have no effect. Use when a project that consumes nix-moat misbehaves.
---

# Diagnose nix-moat

A project using nix-moat runs development commands in a persistent rootless Podman container, the **moat container**. Its **host devshell** provides `moat-ctl` for lifecycle and `moat` for forwarding commands into the **moat devshell**. Inside the container, the **moat launcher** prepares the **moat devshell cache** and starts the **moat server**.

Work from the outside in:

```text
host devshell → moat container → launcher and cache → moat server → forwarded command
```

Diagnose the first failing layer. A missing host export is not a server failure, and a failing command is not a container failure merely because both appear in the same terminal.

Unless a step says otherwise, run commands in the host devshell. Enter it the way the project does rather than calling nix-moat binaries from a store path.

## 1. Confirm the host devshell

The host devshell captures the project's nix-moat configuration when it is entered. Editing the project flake does not update an already-open shell.

```sh
command -v moat moat-ctl
printf '%s\n' "${__NIX_MOAT_PROJECT_ROOT-}" "${__NIX_MOAT_CONTAINER-}"
```

If either executable is missing or the variables are empty, enter the host devshell from the project root. An error with the hint `enter the host devshell` confirms the shell is the problem.

If entering the host devshell itself fails, that failure is the primary fault. Read its error before probing with an unrelated shell.

You are done when you know the host devshell is active and owns the project identity.

## 2. Read the current state

```sh
moat-ctl status
```

`status` is read-only. It reports the project root, container name, container state, and two independent freshness lines: `container-freshness` when a container exists and `devshell-cache-freshness` whenever cache state exists, including after manual teardown. It reports no server freshness line.

If `status` itself fails, read which layer its error names: a missing or invalid host export points back to the host devshell, a project-identity error means this shell or directory does not establish the project root, and a Podman error points to Podman rather than the moat.

Check `project_root` first. If it is not the project you mean to diagnose, the shell is addressing a different moat; enter the host devshell from the intended project root.

Then classify the result:

| Result | Meaning |
| --- | --- |
| `state: absent` | No container exists. This is normal before the first entry or after manual teardown. If entry failed, go to step 3. `devshell-cache-freshness` may still be reported. |
| `state: stopped` | The container exists but is not running. Its filesystem and the cache remain; start it in step 3. |
| `container-freshness: current` | The container matches the configured moat image and Podman creation options. If entry succeeded, go to step 4. If a devshell change was ignored, go to step 5. |
| `container-freshness: stale` | The next entry, `moat-ctl start`, or `moat-ctl restart` recreates the container and discards its filesystem state. The cache is separate and preserved when still valid. If the complaint is lost container state, this explains it. |
| `devshell-cache-freshness: current` | The cache matches the configured watch files. A running server whose loaded fingerprint matches needs no refresh. |
| `devshell-cache-freshness: stale` | The next entry, `moat-ctl start`, or `moat-ctl restart` regenerates the cache and updates the moat devshell environment of a running server in place without recreating the container; container state survives. |

You are done when you know the project identity, container state, and whether container recreation or devshell cache refresh is pending.

## 3. Reproduce startup and stop at the first failure

When entry failed or the container is not ready, run:

```sh
moat-ctl start
```

It reconciles container freshness, refreshes the moat devshell environment of a running server in place when the cache fingerprint changed, waits for the server, and prints state messages. If `status` reported `container-freshness: stale`, this recreates the container and discards its state; a stale devshell cache alone refreshes the server without recreating the container. Run it as a probe only when container loss is acceptable.

Use the first state message or error to find the failing layer:

- **A state message naming a container action (`creating`, `recreating`, `starting`, `stopping`, or `removing`), or an error naming the container, image, or Podman option:** the failure is in container creation or start. Read the captured stderr and fix that operation first. Podman availability, image loading, and creation options are the usual causes.
- **After `generating moat devshell cache`, with a Nix error:** the launcher is evaluating the project flake. The error names the failed evaluation, snapshot, or cache step and preserves the underlying `nix` stderr. The fault is in the project flake, lock file, watch files, or Nix access. During a live refresh, a failure is reported back to the host and the old server keeps serving the old environment.
- **An error saying `cannot refresh moat devshell environment`:** cache regeneration during a live refresh failed. The old server and its active commands are untouched; fix the reported launcher or Nix error and re-enter the host devshell.
- **At `waiting for moat server`, or the container exits before readiness:** the launcher finished or failed before the server became ready. This can follow either a container start or an accepted live refresh. Run `moat-ctl log --tail 200` to read the container's stderr. The launcher's error there names the cache, profile, or wrapper step that failed.

A successful `moat-ctl start` means the container is current and running and the server is ready with the current moat devshell environment.

You are done when startup succeeds or the first broken stage and its underlying error are identified.

## 4. Isolate forwarding and the command environment

Test transport without project tooling:

```sh
moat true
```

If this fails, the host-to-server path is broken:

- An error with `start the host devshell` means the server is not running or ready; return to step 3.
- A protocol version mismatch or `incompatible moat server` means the running container carries a server older than the host client. The container can still report `container-freshness: current`, so use manual teardown (step 5) and enter the host devshell again.

If `moat true` succeeds, transport works and the fault is in the command or its environment. Inspect the environment from inside with `moat sh -c`, for example:

```sh
moat sh -c 'command -v mytool; printf "%s\n" "$PWD" "$PATH"'
```

Compare that with the host:

- **Missing tool inside the moat:** only the moat devshell, command-wrapper packages, and moat/base-image tools are available. Host devshell packages stay on the host. Add the package to the moat devshell, or to the base image for container-level tools, then refresh as described in step 5.
- **Present inside, missing or wrong from a wrapper:** inspect host resolution with `type -a <command>`. Built-in commands, explicit command wrappers, and runtime command wrappers outrank host packages. Re-enter the host devshell after changing wrappers. Runtime wrappers are published when the launcher starts or refreshes, so a failed launcher also leaves them missing.
- **Missing environment variable:** the host environment is not inherited. Only configured `forwardEnv` entries and `moat -e` entries reach the command. Add the variable and re-enter the host devshell for `forwardEnv`.
- **Working-directory failure:** run from within the project root, or pass a `--cwd` path that exists inside the container.
- **Host path missing inside the moat:** the project root is the only host path mounted into the container, at the same absolute path. Other paths such as `/tmp/...` name the container filesystem, so a host file there is absent unless a Podman creation option mounts it. Compare `ls -l <path>` on the host with `moat sh -c 'ls -l <path>'`. Put inputs under the project root, or add the mount through `podmanOptions` and re-enter the host devshell; the changed container fingerprint recreates the container (step 5).
- **Failure only in a terminal:** compare `moat -T` (no TTY) with `moat -t` (forced TTY) to isolate terminal handling.

You are done when you know whether the failure is transport, command lookup, environment, working directory, host-path visibility, or terminal handling.

## 5. Check whether the desired change can take effect

The host devshell snapshots configuration at entry, so re-enter it after editing the project flake. The remaining refresh boundaries are:

| Change | What makes it take effect |
| --- | --- |
| Host packages or `forwardEnv` | Re-enter the host devshell. The container and cache are unaffected. |
| Moat devshell packages, shell hook, or command-wrapper packages | List the changed files in `watchFiles` so the next entry or `moat-ctl start` regenerates the cache and refreshes the moat devshell environment of a running server in place; container state survives. Without watched inputs, stop the container, delete the cache, and start again. Re-enter the host devshell for explicit wrapper changes. |
| `watchFiles` content or list | Re-enter after editing the list. The next entry or `moat-ctl start` regenerates the cache and refreshes the moat devshell environment of a running server in place when the fingerprint changes; the container is not recreated. |
| `podmanOptions`, `image`, or nix-moat itself | Re-enter the host devshell or run `moat-ctl start`; the changed container fingerprint recreates the container automatically, discarding container state and preserving a valid cache. `moat-ctl status` shows `container-freshness: stale` until then. |
| `logLevel` | If its source file is in `watchFiles`, re-enter the host devshell so the cache refreshes and the running server adopts the new log threshold in place. Otherwise stop the container, delete the cache, and start again. Manual teardown is not required. |
| `moatDevShellName` | Stop the container, delete the cache, and start again. The name is part of neither the container fingerprint nor the cache key, so the container is reused. |
| No `watchFiles` configured | Every entry treats the devshell cache as stale and refreshes the moat devshell environment of a running server in place; the container stays current and is reused. This is expected; configure watch files when the cached environment should survive. |

Manual teardown with `moat-ctl teardown` removes only the container, preserving the cache. Use it as the escape hatch to discard container state or to replace an incompatible server, not for image, `podmanOptions`, or `logLevel` changes. To delete the cache, stop the container, remove the project's `.nix-moat/` directory, and start or enter again. This discards the cache, its GC root, generated runtime wrappers, and the launcher configuration file; they are recreated. It removes no other project files and leaves the container in place. Treat teardown, cache deletion, and container recreation as remedies after diagnosis because they discard state.

## Report

Name the first failing layer, the evidence that places the failure there, and the next action. Separate what nix-moat reported from what you inferred, and say when behavior is expected (for example, recreation without watch files) rather than a defect.

If the failure appears to be in nix-moat itself, capture `moat-ctl --version`, `moat --version`, `moat-ctl status`, the relevant tail of `moat-ctl log --tail 200`, and the exact failing command and error.
