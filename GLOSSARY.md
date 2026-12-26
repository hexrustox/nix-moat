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
The devshell entered on the **host** for a project. Its managed lifecycle ensures the **moat container** is current and running, waits for the **server-start handshake** when it starts a container, exports the **project root** and **moat container** name, and provides the **moat client** and `moat-ctl`.
_Avoid_: Outer shell, wrapper shell

**Moat devshell**:
The project-defined devshell exposed as `devShells.<system>.<moat devshell name>` and run inside the **moat container**. It provides the project's packages and environment; nix-moat does not construct it, and it does not provide the **moat server**. Its name is part of the **moat devshell fingerprint**, so changing the **moat devshell name** replaces the **moat container** and invalidates the **moat devshell cache**.
_Avoid_: Inner devshell, container shell

**Moat launcher**:
The `/bin/moat-launcher` process started inside the **moat container**. It owns the project-scoped **moat devshell cache** under `.nix-moat/`, either restoring a valid cached environment or regenerating it from an **evaluation snapshot** with `nix print-dev-env` against `#<moat devshell name>`, then sources the environment and replaces itself with the **moat server**. On a cache miss it sends one **State message**, `generating moat devshell cache`, over the **startup handshake socket** before creating the **evaluation snapshot**, best-effort so a missing listener never blocks launch; a cache hit stays silent. It does not write **State messages** to its own stderr, leaving the **moat container**'s stderr to the **moat server**. With no **watch files**, it never restores the cache and always regenerates.
_Avoid_: Entrypoint, wrapper, cache manager

**Moat devshell cache**:
The project-scoped cached **moat devshell** environment under `.nix-moat/`, including the generated environment script, closure paths, exported profile target, GC root, and metadata recording cache format version 3, the **moat devshell fingerprint** in the `moat-devshell-fingerprint` key when present, profile target, and integrity checksums. The **moat launcher** owns it, and **moat-ctl** never reads or modifies it. Its files are preserved across **moat container** recreation and **manual teardown**; the **moat launcher** treats the cache as valid only while the format version is 3, a **moat devshell fingerprint** is present and matches, and the cache files are intact. An absent **moat devshell fingerprint** (when **watch files** is empty) makes the cache always stale, and caches from an older format version or with the old metadata key miss once and regenerate rather than being read compatibly. Cache hits restore without creating an **evaluation snapshot** or re-verifying watched files. On a miss, regeneration fails closed unless the **evaluation snapshot**'s **moat devshell fingerprint** matches the authoritative fingerprint passed by **moat-ctl** (when a fingerprint is present), leaving any previously published cache untouched and starting no **moat server**. Deleting it under `.nix-moat/` forces regeneration on the next server start.
_Avoid_: Devshell snapshot, environment blob, Nix store cache

**Evaluation snapshot**:
An immutable Nix store copy of the project's evaluation source created on a **moat devshell cache** miss, containing Nix's normal flake source copy plus every configured **watch file** from the **project root**. When **watch files** are configured, the **moat launcher** computes the **moat devshell fingerprint** from this snapshot and the configured **moat devshell name** before running `nix print-dev-env` and evaluates the **moat devshell** selected by the configured **moat devshell name** from the same snapshot, so the environment always corresponds to the verified fingerprint. When **watch files** is empty, there is no **moat devshell fingerprint** to verify and the cache is always regenerated.
_Avoid_: Watch snapshot, source cache, live worktree copy

**Moat client**:
The `moat` executable in the **host devshell**. It parses client options before the command—repeatable `--env`/`-e` environment overrides and `--cwd`—and sends one **forwarded command** to the **moat server** over a versioned bidirectional Unix-socket connection, forwarding stdin and child stdout and stderr as raw bytes, answering server liveness probes with pong, forwarding catchable signals (including job-control stop and continue handling), and mirroring the child's exit code or terminating signal, while a broken stdout or stderr pipe closes the connection and terminates it with `SIGPIPE`; executable spawn failures exit 127 for `ENOENT` and 126 for other spawn errors. It forwards no TTY or terminal state, and an incompatible or old server requires **manual teardown**.
_Avoid_: CLI, wrapper, proxy

**Moat server**:
The foreground process running inside the **moat container** from the **moat image**. It binds its command socket, sends the **server-start handshake**, and accepts concurrent **forwarded commands** from the **moat client**, one thread per connection with blocking I/O and no cross-connection ordering or queueing. It executes each command directly without a shell with the **moat devshell** environment overlaid by raw-byte `--env` overrides, streams stdin, stdout, and stderr with flow-control credits while keeping child output out of container logs, relays client signals to the child's process group, reports exit status and terminating signals, and serializes its operational logs. Each child runs in its own process group while the server is a child subreaper; the server terminates leftover group members and reaps direct and reparented descendants after the direct child exits, the client disconnects, a probe times out, or the server shuts down, and on `SIGINT` or `SIGTERM` it forwards the signal to active commands, removes its socket, and exits 0. Liveness probing is server-only, driven by `NIX_MOAT_PROBE_TIMEOUT` as a non-negative integer number of seconds (default 10, `0` disables), with a separate fixed 10-second initial handshake and command read timeout; it speaks only the versioned bidirectional protocol, so an old **moat server** in an existing **moat container** requires **manual teardown**.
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
A command sent by the **moat client** to the **moat server**, which executes it directly without a shell in the **moat container** using literal argv, an absolute working directory (the client's original host working directory by default, or an absolute `--cwd` or relative `--cwd` resolved lexically against it), and the **moat devshell** environment overlaid with `--env`/`-e` overrides. Its stdin, stdout, and stderr travel over the versioned bidirectional connection as raw bytes with flow-control credits and no PTY or TTY state; its exit code or terminating signal returns to the client only after output drains and cleanup completes, with executable spawn failures reported as structured diagnostics exiting 127 for `ENOENT` and 126 otherwise. It runs in its own process group, which the **moat server** terminates and reaps after the direct child exits, the client disconnects, a liveness probe goes unanswered, or the server shuts down; child output is never mirrored into container logs.
_Avoid_: Request, job, task

### Project identity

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
The packages passed to `mkMoat` as `packages` and made available only in the **host devshell**.
_Avoid_: System packages, local tools

**Moat devshell name** (`moatDevShellName`):
The flake output name of the **moat devshell**, defaulting to `moat`. It must match `[A-Za-z_][A-Za-z0-9_'-]*` and is part of the **moat devshell fingerprint**, so changing it replaces the **moat container** and invalidates the **moat devshell cache**.
_Avoid_: Devshell output, shell name

**Host shellHook** (`shellHook`):
Optional project-provided setup commands that run in the **host devshell** after nix-moat's managed host setup.
_Avoid_: Host hook, post-start script

**Watch files** (`watchFiles`):
**Project-root**-relative paths whose content and existence, together with the configured **moat devshell name**, determine the **moat devshell fingerprint** and therefore whether a **moat container** is current and whether the **moat devshell cache** applies. When none are configured, there is no **moat devshell fingerprint**: the **moat container** is always recreated and the **moat devshell cache** is always stale.
_Avoid_: Watched files, watch list, tracked files

**Podman creation options** (`podmanOptions`):
Extra Podman options passed as individual argv tokens when creating a **moat container**, beyond nix-moat's managed creation flags.
_Avoid_: Podman flags, extra args, container options

**Moat devshell fingerprint**:
A fixed-length value derived from the configured **moat devshell name** and the **watch files** and their existence and content, stored on a **moat container** in the `nix-moat.moat-devshell-fingerprint` label to determine whether it is current and in **moat devshell cache** metadata under the `moat-devshell-fingerprint` key to determine whether the cached environment applies. It ignores **watch-file** ordering and exact duplicate paths. It is absent when **watch files** is empty, regardless of the configured **moat devshell name**; absence never matches, always making the **moat container** and **moat devshell cache** stale.
_Avoid_: Watch hash, file checksum

**options fingerprint**:
A fixed-length value derived from the configured **Podman creation options** in order, stored on a **moat container** to determine whether it is current. It is independent of the **moat devshell fingerprint**: changing **Podman creation options** replaces the container without invalidating a valid **moat devshell cache**, while changing the **moat devshell name** or **watch files** leaves the **options fingerprint** unchanged.
_Avoid_: Option hash, config hash

**Manual teardown**:
The explicit removal of a project's **moat container** so the next **host devshell** entry creates a fresh one. It removes only the **moat container** and preserves the **moat devshell cache** under `.nix-moat/`, so it no longer refreshes the **moat devshell** environment. It remains the escape hatch for changes not captured by the **moat devshell name**, **watch files**, or **Podman creation options**, such as changes to the **moat image**, including the **moat server**, or nix-moat itself; deleting the cache under `.nix-moat/` is the escape hatch for **moat devshell** changes not covered by the **moat devshell name** or **watch files**.
_Avoid_: Reset, rebuild, cleanup
