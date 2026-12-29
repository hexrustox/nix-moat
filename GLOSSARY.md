# nix-moat

nix-moat isolates a project's development commands in a persistent, per-project rootless Podman environment while keeping a **host devshell** as the entry point.

## Language

### Core concepts

**Moat**:
A project's isolated execution environment, consisting of its **moat container** and the **moat devshell**, **moat server**, and project commands running inside it. Each **project root** has its own moat.
_Avoid_: Sandbox, devcontainer, container environment

**Host**:
The developer's machine and environment outside a **moat container**. The host supplies Podman and the developer's initial **host devshell**.
_Avoid_: Outer system, base environment

**Moat container**:
The persistent rootless Podman container that holds a project's **moat**, named `nix-moat-<sanitized-basename>-<project id>`. It survives **host devshell** entries while its **moat devshell fingerprint**, stored in the `nix-moat.moat-devshell-fingerprint` label, and its **options fingerprint** match; a missing **moat devshell fingerprint** (when **watch files** is empty) always makes it stale. Otherwise nix-moat replaces it automatically when the **moat devshell name**, **watch files**, or **Podman creation options** change, discarding its previous container state while preserving the **moat devshell cache**; **manual teardown** removes it explicitly.
_Avoid_: Pod, VM, sandbox

### Devshells and processes

**Host devshell**:
The devshell entered on the **host** for a project, composed by the project from the `hostDevShell` fragment returned by `mkMoat` together with any **host packages** and host setup of its own. Its managed lifecycle ensures the **moat container** is current and running, waits for the **server-start handshake** when it starts a container, exports the **project root**, **moat container** name, and runtime command wrapper directory, provides the **moat client**, `moat-ctl`, and explicit **command wrapper** packages, and unconditionally prepends the runtime command wrapper directory to `PATH`.
_Avoid_: Outer shell, wrapper shell

**Moat devshell**:
The project-defined devshell selected by the configured **moat devshell name** and run inside the **moat container**, composed by the project from the `moatDevShell` fragment returned by `mkMoat` into either a named output in the project-root flake or a devshell in a nested flake within the **project root**. The fragment contributes the deduplicated `lib.getBin` outputs of packages referenced by **command wrappers** and a shell hook that always exports their absolute paths as a JSON array in `__NIX_MOAT_COMMAND_WRAPPER_PACKAGES` for the **moat launcher**; it does not provide the **moat server**. It is evaluated from the **evaluation snapshot**, its package list and environment contract are not additional freshness inputs, and its canonical selector is part of the **moat devshell fingerprint**, so changing the **moat devshell name** replaces the **moat container** and invalidates the **moat devshell cache**.
_Avoid_: Inner devshell, container shell

**Moat launcher**:
The `/bin/moat-launcher` process started inside the **moat container**. It owns the project-scoped **moat devshell cache** under `.nix-moat/` and the fixed runtime command wrapper directory `.nix-moat/command-wrapper-binaries/`, either restoring a valid cached environment or regenerating it from an **evaluation snapshot** with `nix print-dev-env` against the installable derived from the snapshot and the canonical **moat devshell name**: `<snapshot>#<name>` for root-flake selectors, `<snapshot>/<relative-path>` with no fragment for a nested flake's default devshell, and `<snapshot>/<relative-path>#<name>` passed as literal argv for a named nested devshell. It then sources the environment and, before replacing itself with the **moat server**, reads `__NIX_MOAT_COMMAND_WRAPPER_PACKAGES`, fails startup when it is unset or empty or contains malformed JSON, non-array values, non-string entries, or non-absolute paths, accepts `[]` as an empty package list, recursively replaces the runtime command wrapper directory, and publishes runtime **command wrappers** for usable executable binaries in the contributed packages' `bin` directories while skipping `moat` and `moat-ctl`; filesystem failures under that directory fail startup. On a cache miss it sends one **State message**, `generating moat devshell cache`, over the **startup handshake socket** before creating the **evaluation snapshot**, best-effort so a missing listener never blocks launch; a cache hit stays silent. It does not write **State messages** to its own stderr, leaving the **moat container**'s stderr to the **moat server**. With no **watch files**, it never restores the cache and always regenerates.
_Avoid_: Entrypoint, wrapper, cache manager

**Moat devshell cache**:
The project-scoped cached **moat devshell** environment under `.nix-moat/`, including the generated environment script, closure paths, exported profile target, GC root, and metadata recording cache format version 3, the **moat devshell fingerprint** in the `moat-devshell-fingerprint` key when present, profile target, and integrity checksums. The **moat launcher** owns it, and **moat-ctl** never reads or modifies it. Its files are preserved across **moat container** recreation and **manual teardown**; the **moat launcher** treats the cache as valid only while the format version is 3, a **moat devshell fingerprint** is present and matches, and the cache files are intact. An absent **moat devshell fingerprint** (when **watch files** is empty) makes the cache always stale, and caches from an older format version or with the old metadata key miss once and regenerate rather than being read compatibly. Cache hits restore without creating an **evaluation snapshot** or re-verifying watched files. On a miss, regeneration fails closed unless the **evaluation snapshot**'s **moat devshell fingerprint** matches the authoritative fingerprint passed by **moat-ctl** (when a fingerprint is present), leaving any previously published cache untouched and starting no **moat server**. Deleting it under `.nix-moat/` forces regeneration on the next server start.
_Avoid_: Devshell snapshot, environment blob, Nix store cache

**Evaluation snapshot**:
An immutable Nix store copy of the project's evaluation source created on a **moat devshell cache** miss, containing Nix's normal flake source copy plus every configured **watch file** from the **project root**. Nested flakes selected by the **moat devshell name** are evaluated from this same snapshot; selecting one creates no separate archive and adds no implicit **watch files**. When **watch files** are configured, the **moat launcher** computes the **moat devshell fingerprint** from this snapshot and the configured canonical **moat devshell name** before running `nix print-dev-env` and evaluates the **moat devshell** selected by the configured **moat devshell name** from the same snapshot, so the environment always corresponds to the verified fingerprint. When **watch files** is empty, there is no **moat devshell fingerprint** to verify and the cache is always regenerated.
_Avoid_: Watch snapshot, source cache, live worktree copy

**Moat client**:
The `moat` executable in the **host devshell** that sends one **forwarded command** to the **moat server** and connects its standard streams, terminal, signals, job control, and exit outcome to the invoking process, answering server liveness probes even while streams are blocked. It selects **TTY mode** automatically when its stdin and stdout are terminals and accepts `-t`/`--tty` and `-T`/`--no-tty` to force or disable it; in **TTY mode** it connects the local terminal to the command's **PTY**, forwarding raw input, the merged terminal stream, window-size changes, and the host `TERM` when set unless explicitly overridden, and restores local terminal state on every exit path including job-control suspension. It accepts working-directory and raw environment override options, reports structured failures with shell-compatible spawn exit statuses, and requires **manual teardown** when the **moat server** is incompatible.
_Avoid_: CLI, wrapper, proxy

**Moat server**:
The foreground process in the **moat container** that accepts concurrent **forwarded commands** over its command socket, runs each in its own process group with the **moat devshell** environment, and forwards streams, signals, and exit outcomes while keeping child output out of container logs. In **TTY mode** it allocates a **PTY**, runs the command with the **PTY** as its controlling terminal and standard streams, forwards the merged terminal stream and terminal input, and applies initial and updated window sizes. For both modes it applies flow control, cleans up and reaps command process groups and escaped descendants after exit, disconnect, probe timeout, or shutdown, probes idle clients, and shuts down cleanly on termination signals; a **PTY** allocation failure is reported as a structured error without disturbing other connections.
_Avoid_: Daemon, agent, runner

**Server-start handshake**:
The framed notification protocol over the **startup handshake socket** by which a **moat launcher** reports **State messages** and a **moat server** reports readiness to waiting `moat-ctl` after binding and securing its command socket. Each connection carries one bounded frame with a one-byte message kind, a little-endian 32-bit payload length, and a payload: the **State message** uses kind `0x01` with a non-empty single-line UTF-8 payload containing no control characters, and server ready uses kind `0x02` with an empty payload. `moat-ctl` relays each **State message** from the **moat launcher** to the **host devshell**'s stderr as `moat-launcher: <phrase>` and keeps waiting for readiness. New **moat containers** advertise protocol `v2`; `moat-ctl` waits only for `v2` containers, keeps a running current container non-blocking, treats `v1` and unlabeled stopped containers as legacy starts without waiting, and manual container starts continue when no `moat-ctl` is listening.
_Avoid_: Health check, readiness probe

**Server-start wait**:
The host-side wait in `moat-ctl` for the **server-start handshake** after starting a **moat container**, while also watching for container exit. It relays **State messages** from the **moat launcher**; readiness observed first succeeds, while an observed exit before readiness fails with the container's exit status.
_Avoid_: Readiness probe, startup timeout

**Startup handshake socket**:
The project-local Unix socket `.nix-moat/startup.sock` owned by `moat-ctl` while waiting for a **server-start handshake**. It carries one framed handshake message per connection, ignores clean EOF or read timeouts before any frame byte as probes, and is independent of the **moat devshell cache** and the **moat server**'s command socket.
_Avoid_: Ready socket, lock socket

**State message**:
A single-line phase notification formatted `<tool>: <present-participle phrase>` with no control characters that is neither a result nor an error. `moat-ctl` writes its own **State messages** to the **host devshell**'s stderr and relays each **State message** from the **moat launcher** received over the **startup handshake socket** as `moat-launcher: <phrase>`, keeping the **host devshell** informed while waiting for the **moat server**. The **moat launcher** sends its **State message** over that socket rather than writing it to its own stderr; the **moat container**'s stderr remains owned by the **moat server**.
_Avoid_: Progress bar, status line, log message

**Forwarded command**:
A command sent by a **moat client** to the **moat server** and run directly without a shell in the **moat container** in an absolute working directory with the **moat devshell** environment overlaid by raw-byte overrides. Its standard streams are forwarded bidirectionally with flow control, as separate stdout and stderr streams in non-TTY stream mode or, in **TTY mode**, on a **PTY** with a single merged terminal stream and the **PTY** as its controlling terminal. Its signals and exit outcome are mirrored to the client, and its process group is cleaned up and reaped before the outcome returns while child output stays out of container logs.
_Avoid_: Request, job, task

**Forwarded environment**:
The ordered list of raw `--env` specifications configured by `forwardEnv` and prepended to the **moat client**'s command-line `--env` list for every **forwarded command**, resolved on the **host** at invocation time. It accepts the same `KEY`, `KEY=VALUE`, `PREFIX*`, and `*` forms as command-line `--env`, with later duplicate keys winning and explicit command-line entries overriding configured entries for the same key; in **TTY mode**, an explicit `TERM` from either source prevents implicit host `TERM` forwarding. It applies only to the current **forwarded command** and does not alter the **moat container**, **moat devshell cache**, or fingerprints; malformed configured specifications are structured runtime failures, while malformed command-line `--env` entries remain usage errors.
_Avoid_: Default env, client env

**Owned environment**:
The complete set of nix-moat-owned environment variables belonging to a binary or to the generated **host devshell** shell, with one shared Rust vocabulary and ownership manifest. The **moat client** owns client configuration and the **project root**; `moat-ctl` owns lifecycle configuration, the **project root**, and the **moat container** name; the **moat launcher** owns launcher configuration, server path, and command-wrapper package list; the **moat server** owns its probe timeout; and the generated **host devshell** shell owns the runtime command wrapper directory, which no binary captures. Ownership may overlap so that a variable consumed by more than one binary is owned by each of them. Each binary captures and removes its complete owned set at process entry before command-line parsing, branch selection, validation, or spawning a child, leaves unowned variables—including other nix-moat-prefixed names—in place, and keeps captured values as raw operating-system strings until the active path consumes them through a named access policy. It is distinct from the **forwarded environment**, which is configured on the host for the current **forwarded command**.
_Avoid_: Process environment, internal env, config env

**PTY**:
A pseudo-terminal allocated by the **moat server** for a **forwarded command** in **TTY mode**, giving the command a controlling terminal with a line discipline, terminal job control, and a single terminal stream that merges stdout and stderr. The command's standard input, output, and error are attached to the terminal side while the **moat client** forwards bytes and terminal events to and from the **moat server**.
_Avoid_: Virtual terminal emulator, terminal multiplexer, remote shell

**TTY mode**:
The terminal-forwarding mode of a **forwarded command** in which the **moat server** runs it on a **PTY** and the **moat client** connects its local terminal, forwarding keystrokes, merged terminal output, window-size changes, and the host terminal type. It is selected automatically when client stdin and stdout are terminals, forced with `-t`/`--tty`, or disabled with `-T`/`--no-tty`; passing both flags is a usage error. Without **TTY mode**, forwarding uses byte-stream mode with separate stdout and stderr and unchanged pipeline behavior.
_Avoid_: Interactive mode, terminal session

### Project identity

**Project identity**:
The pair of a **project root** and **moat container** name identifying which moat a host-side invocation targets. A **host devshell** exports it for its project; `moat-ctl` resolves it from the current directory on **host devshell** entry or when no identity is exported, while management invocations use the exported identity.
_Avoid_: Project key, container tuple, moat selection

**Project root**:
The canonical absolute path of the nearest ancestor directory containing `flake.nix`, resolved upward from the current directory with symlinks followed. It determines a project's **project id** and is the only host path mounted into the **moat container**.
_Avoid_: Workspace, repo root, project directory

**Project id**:
The identifier derived from a project's canonical **project root** that distinguishes projects and checkouts. Together with the sanitized basename of the **project root**, it determines the name of the **moat container**.
_Avoid_: Hash, slug, project key

**Base image**:
An optional project-supplied image beneath the **moat image**, given to `mkMoat` as `image` when it is a Nix derivation or a path to a single-image Linux Docker archive matching the target system architecture. It provides container-level filesystem content and tools that do not belong in **host packages** or the **moat devshell**; nix-moat's managed layer sits above it, base tags are discarded, and base configuration is ignored except for inherited `Env` rules.
_Avoid_: Parent image, upstream image, base layer, root filesystem

**Moat image**:
The pinned, Nix-built OCI image used to create a **moat container**. It is built on top of an optional **base image** with nix-moat's managed layer above it, providing Nix, the **moat launcher**, the **moat server**, and minimal bootstrap tools but none of the project's packages or source.
_Avoid_: Docker image, container image

### Configuration and lifecycle

**Host packages**:
The project's own packages composed into the **host devshell** alongside the `hostDevShell` fragment returned by `mkMoat`, available only on the **host**. `mkMoat` does not accept a host `packages` argument; on `PATH`, **host packages** follow built-in nix-moat packages and explicit **command wrapper** packages, and the unconditionally prepended runtime command wrapper directory can shadow same-named **host packages**.
_Avoid_: System packages, local tools

**Command wrapper** (`commandWrappers`):
An executable in the **host devshell** that runs a command in the **moat devshell** through the **moat client**, forwarding the caller's arguments verbatim; each `commandWrappers` entry is either a package derivation or an explicit spec with required `command` (a non-empty plain string treated as one argv token or a non-empty list of non-empty plain strings without Nix string context), optional `options` defaulting to `[]`, optional `name` defaulting to the basename of the first command token and matching `[A-Za-z0-9_][A-Za-z0-9._+-]*`, and optional `package` defaulting to the nixpkgs attribute named by that basename, with no `null` opt-out. Every entry's package contributes its `lib.getBin` output to `moatDevShell.packages` deduplicated in first-declaration order, and `moatDevShell.shellHook` always exports those absolute paths as a JSON array in `__NIX_MOAT_COMMAND_WRAPPER_PACKAGES`; a bare package entry creates no explicit host wrapper, while an explicit spec creates a `writeShellScriptBin`-shaped host package named `name` in `hostDevShell.packages` after the built-in **moat client** and `moat-ctl` packages, executing `moat` via `PATH` with shell-quoted `options`, shell-quoted fixed command tokens, and `"$@"`. Evaluation rejects unknown fields, missing `command`, wrong types or Nix string context, invalid names, and missing or non-derivation default packages with `nix-moat:` errors; duplicate explicit names are both emitted in declaration order so the first is reached on `PATH`, while package contributions are retained. After the **moat launcher** loads the **moat devshell** environment it recreates the fixed `.nix-moat/command-wrapper-binaries` directory and publishes runtime **command wrappers** (`#!/usr/bin/env bash` and `exec moat <binary> "$@"`) for usable direct executable files and symlinks in contributed packages' `bin` directories, processing packages in environment-variable order with sorted binary names and skipping `moat`, `moat-ctl`, unsafe names, unusable entries, and duplicate names so the first discovered binary wins; `moat-ctl shell-hook` always exports that directory as `__NIX_MOAT_COMMAND_WRAPPER_DIR`, and the **host devshell** hook unconditionally prepends it to `PATH` while removing any earlier occurrence. **Command wrapper** configuration and the package environment contract do not affect the **moat image**, **moat container** labels, **moat devshell fingerprint**, **options fingerprint**, cache keys, or launcher configuration; changing contributed packages follows the same **moat devshell cache** rules as other **moat devshell** changes not captured by **watch files**, while explicit wrapper changes take effect on the next **host devshell** entry without touching the **moat container**. Because the runtime directory is fixed and shared, an older concurrent **host devshell** can observe rewritten runtime wrappers after another entry starts a new **moat container**, and because it is unconditionally prepended to `PATH`, it can shadow same-named built-in, explicit, or **host packages** commands except that runtime wrappers for `moat` and `moat-ctl` are never created.
_Avoid_: Alias, shim, wrapper shell, outer shell

**Moat devshell name** (`moatDevShellName`):
The selector for the **moat devshell**, defaulting to `moat`. It is either a bare flake output name matching `[A-Za-z_][A-Za-z0-9_'-]*` in the project-root flake, or a project-root-relative flake path selector beginning with `./`, optionally followed by `#<name>` where `<name>` matches the same pattern. `./` addresses the project root and `./<path>` addresses a nested flake. Paths are normalized lexically: `.` components and trailing slashes are discarded, `..` pops a preceding component, and absolute paths or paths that escape the **project root** are rejected, as are malformed selectors, `.` without `./`, and empty or invalid names after `#`. Root selectors normalize to canonical bare-name form (`./` and `./#default` become `default`, and `./#<name>` becomes `<name>`), and nested default selection normalizes to the short path form (`./sub#default` becomes `./sub`). Its canonical spelling is part of the **moat devshell fingerprint**, so changing it replaces the **moat container** and invalidates the **moat devshell cache**.
_Avoid_: Devshell output, shell name

**Host shellHook** (`shellHook`):
Project-provided setup commands composed into a **host devshell** after nix-moat's managed host setup from the `hostDevShell` fragment; `mkMoat` no longer accepts a host `shellHook` argument.
_Avoid_: Host hook, post-start script

**Watch files** (`watchFiles`):
**Project-root**-relative paths whose content and existence, together with the configured **moat devshell name**, determine the **moat devshell fingerprint** and therefore whether a **moat container** is current and whether the **moat devshell cache** applies. When none are configured, there is no **moat devshell fingerprint**: the **moat container** is always recreated and the **moat devshell cache** is always stale.
_Avoid_: Watched files, watch list, tracked files

**Podman creation options** (`podmanOptions`):
Extra Podman options passed as individual argv tokens when creating a **moat container**, beyond nix-moat's managed creation flags.
_Avoid_: Podman flags, extra args, container options

**Moat devshell fingerprint**:
A fixed-length value derived from the configured canonical **moat devshell name**—whether a bare name or a normalized project-root-relative flake path selector—and the **watch files** and their existence and content, stored on a **moat container** in the `nix-moat.moat-devshell-fingerprint` label to determine whether it is current and in **moat devshell cache** metadata under the `moat-devshell-fingerprint` key to determine whether the cached environment applies. Equivalent spellings of a **moat devshell name** share one fingerprint, existing bare-name fingerprints are unchanged, and it ignores **watch-file** ordering and exact duplicate paths. It is absent when **watch files** is empty, regardless of the configured **moat devshell name**; absence never matches, always making the **moat container** and **moat devshell cache** stale.
_Avoid_: Watch hash, file checksum

**options fingerprint**:
A fixed-length value derived from the configured **Podman creation options** in order, stored on a **moat container** to determine whether it is current. It is independent of the **moat devshell fingerprint**: changing **Podman creation options** replaces the container without invalidating a valid **moat devshell cache**, while changing the **moat devshell name** or **watch files** leaves the **options fingerprint** unchanged.
_Avoid_: Option hash, config hash

**Manual teardown**:
The explicit removal of a project's **moat container** with `moat-ctl teardown` so the next **host devshell** entry creates a fresh one. It removes only the **moat container** and preserves the **moat devshell cache** under `.nix-moat/`, so it no longer refreshes the **moat devshell** environment. It remains the escape hatch for changes not captured by the **moat devshell name**, **watch files**, or **Podman creation options**, such as changes to the **moat image**, including the **moat server**, or nix-moat itself; deleting the cache under `.nix-moat/` is the escape hatch for **moat devshell** changes not covered by the **moat devshell name** or **watch files**.
_Avoid_: Reset, rebuild, cleanup
