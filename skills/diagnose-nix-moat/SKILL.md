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

`status` is read-only. It reports the project root, container name, container state, and, when a container exists, whether it is fresh for the configured watch files.

If `status` itself fails, read which layer its error names: a missing or invalid host export points back to the host devshell, a project-identity error means this shell or directory does not establish the project root, and a Podman error points to Podman rather than the moat.

Check `project_root` first. If it is not the project you mean to diagnose, the shell is addressing a different moat; enter the host devshell from the intended project root.

Then classify the result:

| Result | Meaning |
| --- | --- |
| `state: absent` | No container exists. This is normal before the first entry. If entry failed, go to step 3. |
| `state: stopped` | The container exists but is not running. Its filesystem and the cache remain; start it in step 3. |
| `state: running`, `freshness: current` | Lifecycle is current. If entry succeeded, go to step 4. If a configuration change was ignored, go to step 5. |
| `freshness: stale` | The next entry or `moat-ctl start` recreates the container and discards its filesystem state. The cache is separate: it is reused only when its fingerprint still matches, otherwise it regenerates. If the complaint is lost container state, this explains it. |

You are done when you know the project identity, container state, and whether recreation is pending.

## 3. Reproduce startup and stop at the first failure

When entry failed or the container is not ready, run:

```sh
moat-ctl start
```

It makes the container current and running, waits for the server, and prints state messages. If `status` reported `stale`, this recreates the container and discards its state. Run it as a probe only when that loss is acceptable.

Use the first state message or error to find the failing layer:

- **A state message naming a container action (`creating`, `recreating`, `starting`, `stopping`, or `removing`), or an error naming the container, image, or Podman option:** the failure is in container creation or start. Read the captured stderr and fix that operation first. Podman availability, image loading, and creation options are the usual causes.
- **After `generating moat devshell cache`, with a Nix error:** the launcher is evaluating the project flake. The error names the failed evaluation, snapshot, or cache step and preserves the underlying `nix` stderr. The fault is in the project flake, lock file, watch files, or Nix access before the server exists.
- **At `waiting for moat server`, or the container exits before readiness:** the launcher finished or failed before the server became ready. Run `moat-ctl log --tail 200` to read the container's stderr. The launcher's error there names the cache, profile, or wrapper step that failed.

A successful `moat-ctl start` means the container, launcher, and server are ready.

You are done when startup succeeds or the first broken stage and its underlying error are identified.

## 4. Isolate forwarding and the command environment

Test transport without project tooling:

```sh
moat true
```

If this fails, the host-to-server path is broken:

- An error with `start the host devshell` means the server is not running or ready; return to step 3.
- A protocol version mismatch or `incompatible moat server` means the running container carries a server older than the host client. The container can still be fresh by watch files, so use manual teardown (step 5) and enter the host devshell again.

If `moat true` succeeds, transport works and the fault is in the command or its environment. Inspect the environment from inside with `moat sh -c`, for example:

```sh
moat sh -c 'command -v mytool; printf "%s\n" "$PWD" "$PATH"'
```

Compare that with the host:

- **Missing tool inside the moat:** only the moat devshell, command-wrapper packages, and moat/base-image tools are available. Host devshell packages stay on the host. Add the package to the moat devshell, or to the base image for container-level tools, then refresh.
- **Present inside, missing or wrong from a wrapper:** inspect host resolution with `type -a <command>`. Built-in commands, explicit command wrappers, and runtime command wrappers outrank host packages. Re-enter the host devshell after changing wrappers. Runtime wrappers are published when the launcher starts, so a failed launcher also leaves them missing.
- **Missing environment variable:** the host environment is not inherited. Only configured `forwardEnv` entries and `moat -e` entries reach the command. Add the variable and re-enter the host devshell for `forwardEnv`.
- **Working-directory failure:** run from within the project root, or pass a `--cwd` path that exists inside the container.
- **Host path missing inside the moat:** the project root is the only host path mounted into the container, at the same absolute path. Other paths such as `/tmp/...` name the container filesystem, so a host file there is absent unless a Podman creation option mounts it. Compare `ls -l <path>` on the host with `moat sh -c 'ls -l <path>'`. Put inputs under the project root, or add the mount through `podmanOptions` and perform manual teardown (step 5).
- **Failure only in a terminal:** compare `moat -T` (no TTY) with `moat -t` (forced TTY) to isolate terminal handling.

You are done when you know whether the failure is transport, command lookup, environment, working directory, host-path visibility, or terminal handling.

## 5. Check whether the desired change can take effect

The host devshell snapshots configuration at entry, so re-enter it after editing the project flake. The remaining refresh boundaries are:

| Change | What makes it take effect |
| --- | --- |
| Host packages or `forwardEnv` | Re-enter the host devshell. The container and cache are unaffected. |
| Moat devshell packages, shell hook, or command-wrapper packages | List the changed files in `watchFiles` so entry recreates the container and regenerates the cache. Without them, stop the container, delete the cache, and start again. Re-enter the host devshell for wrapper changes. |
| `watchFiles` content or list | Re-enter after editing the list. The next entry or `moat-ctl start` recreates a stale container and regenerates a cache whose fingerprint changed. |
| `podmanOptions`, `image`, nix-moat itself, or `logLevel` | Perform manual teardown with `moat-ctl teardown`, then enter the host devshell and start again. Teardown preserves the cache but discards container state. |
| `moatDevShellName` | Perform manual teardown and delete the cache, then enter the host devshell. The name is part of neither the container fingerprint nor the cache key. |
| No `watchFiles` configured | Every entry treats the container and cache as stale. This is expected; configure watch files when container state and cached environment should survive. |

To delete the cache, stop the container, remove the project's `.nix-moat/` directory, and start or enter again. This discards the cache, its GC root, and generated runtime wrappers; they are recreated. It removes no other project files and leaves the container in place. Treat teardown, cache deletion, and container recreation as remedies after diagnosis because they discard state.

## Report

Name the first failing layer, the evidence that places the failure there, and the next action. Separate what nix-moat reported from what you inferred, and say when behavior is expected (for example, recreation without watch files) rather than a defect.

If the failure appears to be in nix-moat itself, capture `moat-ctl --version`, `moat --version`, `moat-ctl status`, the relevant tail of `moat-ctl log --tail 200`, and the exact failing command and error.
