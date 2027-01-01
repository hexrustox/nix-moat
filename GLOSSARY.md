# nix-moat

nix-moat isolates a project's development commands in a persistent, per-project rootless Podman environment while keeping a **host devshell** as the entry point.

## Language

### Core concepts

**Moat**:
A project's isolated execution environment, consisting of its **moat container** and the **moat devshell**, **moat server**, and project commands running inside it. Each **project root** has its own moat.
_Avoid_: Sandbox, devcontainer, container environment

**Host**:
The developer's machine and environment outside a **moat container**; it supplies Podman and the developer's initial **host devshell**.
_Avoid_: Outer system, base environment

**Moat container**:
The persistent rootless Podman container that holds a project's **moat**. nix-moat replaces it automatically when its **container fingerprint** no longer matches the `nix-moat.container-fingerprint` label, preserving the **moat devshell cache** but discarding container state. A changed **moat devshell fingerprint** does not recreate the container: it refreshes the **moat devshell cache** and updates the **moat devshell environment** of a running **moat server** in place. **Manual teardown** remains the explicit escape hatch.
_Avoid_: Pod, VM, sandbox

**Container fingerprint**:
The digest over the **moat image**'s content identity and all configured **Podman creation options** verbatim in configured order. It is stored in the `nix-moat.container-fingerprint` label and determines whether the **moat container** is current: a missing or mismatched label makes the container stale and causes recreation on the next lifecycle command, discarding container state while preserving a valid **moat devshell cache**. It uses the **moat image**'s derivation and store identity rather than image reference spelling, and is independent of **watch files**, the **moat devshell name**, and the **Log level**.
_Avoid_: Devshell fingerprint, image tag fingerprint, options hash

### Devshells and processes

**Host devshell**:
The devshell entered on the **host** for a project, providing the **moat client** and **command wrappers** alongside the project's own **host packages** and setup. Entering it establishes the project's **project identity**, ensures the **moat container** is current and running, and reconciles a running **moat server** with the current **moat devshell environment** before commands are forwarded into the **moat devshell**.
_Avoid_: Outer shell, wrapper shell

**Moat devshell**:
The project-defined devshell selected by the **moat devshell name** and run inside the **moat container**, providing the environment and packages for **forwarded commands** but not the **moat server**. It is evaluated from the **evaluation snapshot**, and its selector does not affect the **moat devshell fingerprint**.
_Avoid_: Inner devshell, container shell

**Moat devshell environment**:
The environment produced by the **moat devshell** and stored in the **moat devshell cache**, in which the **moat server** runs and which **forwarded commands** inherit before **forwarded environment** overlays. It includes the **Log level** exported by the **moat devshell** hook, and a running **moat server** adopts a refreshed **moat devshell environment** in place when the **moat devshell fingerprint** changes.
_Avoid_: Inner environment, shell environment

**Moat launcher**:
The process started inside the **moat container** that prepares the **moat devshell environment** before the **moat server** runs. It reads the project-local launcher configuration file written by `moat-ctl`, restores or regenerates the **moat devshell cache**, publishes **runtime command wrappers**, and reports progress as **State messages**. During a live refresh, the **moat server** runs it in cache-preparation mode and then re-executes it in place to start the refreshed **moat server**.
_Avoid_: Entrypoint, wrapper, cache manager

**Moat devshell cache**:
The project-scoped cache of the **moat devshell environment**, owned by the **moat launcher** and preserved across **moat container** recreation and **manual teardown**. It is valid when it matches the **moat devshell fingerprint** and its artifacts are intact, does not depend on the **moat devshell name**, and is regenerated when stale or deleted. A changed **moat devshell fingerprint** regenerates the cache and refreshes the **moat devshell environment** of a running **moat server** in place without recreating the container.
_Avoid_: Devshell snapshot, environment blob, Nix store cache

**Evaluation snapshot**:
A frozen copy of the project's source and configured **watch files** used to evaluate the **moat devshell** and compute the **moat devshell fingerprint**. With no **watch files**, there is no fingerprint and the cache is always regenerated.
_Avoid_: Watch snapshot, source cache, live worktree copy

**Moat client**:
The host-side executable that sends one **forwarded command** to the **moat server** and connects the invoking process's streams, terminal, signals, and exit outcome to it. It selects **TTY mode** automatically for terminal invocations, allows forcing or disabling it, and requires **manual teardown** when the **moat server** is incompatible.
_Avoid_: CLI, wrapper, proxy

**Moat server**:
The foreground process inside the **moat container** that accepts concurrent **forwarded commands** and runs each in the **moat devshell environment**. It forwards streams, signals, and exit outcomes, provides a pseudo-terminal for **TTY mode**, and cleans up each command's processes before returning the outcome. It applies the **Log level** threshold centrally and adopts a refreshed **moat devshell environment** in place: a reconcile request matching its loaded **moat devshell fingerprint** stays silent, otherwise it prepares the cache first and, after success, stops accepting commands, cleans up active commands, and re-executes the **moat launcher** to start a new server; a failed preparation leaves it serving the old environment.
_Avoid_: Daemon, agent, runner

**Server-start handshake**:
The exchange over the **startup handshake socket** by which the **moat launcher** reports **State messages** and the **moat server** announces readiness to a waiting `moat-ctl`. It covers readiness after container start and after an accepted in-place server refresh; `moat-ctl` relays those messages to the **host devshell** while waiting for readiness.
_Avoid_: Health check, readiness probe

**Server-start wait**:
The host-side wait in `moat-ctl` for the **server-start handshake** after starting, creating, or recreating a **moat container** or after the **moat server** accepts an in-place refresh, while also watching for container exit. It succeeds when readiness is observed before exit and fails with the container's exit status if the container exits first.
_Avoid_: Readiness probe, startup timeout

**Startup handshake socket**:
The project-local socket used for the **server-start handshake**, independent of the **moat devshell cache** and the **moat server**'s command channel.
_Avoid_: Ready socket, lock socket

**State message**:
A single-line phase notification from a nix-moat tool to the user that is neither a result nor an error.
_Avoid_: Progress bar, status line, log message

**Log message**:
A single operational event written by the **moat server** to the **moat container**'s stderr, with a level of `ERROR`, `WARNING`, or `INFO` selected by its cause rather than its severity. It is distinct from a **State message** and from a user-facing error message.
_Avoid_: Log line, status message, audit event

**Log level**:
The configured minimum level for emitted **Log messages**, one of `error`, `warning`, or `info`, corresponding to the **Log message** levels ordered `ERROR` > `WARNING` > `INFO`. It acts only as a threshold on **Moat server** **Log messages**; it does not change event classification or affect **State messages**, user-facing error messages, **Moat launcher** output, or **forwarded command** behavior. The **moat server** applies the threshold centrally to every **Log message**: emitters assign each line's level by cause and do not check the threshold or suppress qualifying lines locally. The threshold is part of the **moat devshell environment**: the **moat devshell** hook exports it for the **moat server**, so a changed `logLevel` follows **moat devshell cache** freshness: the next **host devshell** entry or `moat-ctl start` updates a running **moat server** in place without recreating the **moat container**. A `logLevel` change that does not change the **moat devshell fingerprint** requires deleting the **moat devshell cache** and restarting the container, not **manual teardown**.
_Avoid_: Verbosity, log verbosity, debug level

**Forwarded command**:
A command sent by a **moat client** to the **moat server** and run directly, without a shell, in the **moat container** with a client-supplied working directory and the **moat devshell** environment overlaid by the **forwarded environment**. Its streams, signals, terminal, and exit outcome are forwarded, and its processes are cleaned up before the outcome returns.
_Avoid_: Request, job, task

**Forwarded environment**:
The environment overrides supplied from the **host** for a single **forwarded command**, combining configured and command-line entries. Later duplicate keys win, command-line entries override configured ones, and it affects neither the **moat container**, the **moat devshell cache**, nor any **fingerprint**.
_Avoid_: Default env, client env

**TTY mode**:
The terminal-forwarding mode of a **forwarded command** in which the **moat server** gives the command a pseudo-terminal and the **moat client** connects its local terminal, forwarding keystrokes, merged output, window-size changes, and terminal type. It is selected automatically when the client's input and output are terminals, can be forced or disabled, and otherwise commands use byte-stream forwarding with separate output streams.
_Avoid_: Interactive mode, terminal session

### Project identity

**Project identity**:
The pair of a **project root** and **moat container** name identifying which moat a host-side invocation targets. A **host devshell** exports it for its project, and host-side commands rely on it rather than discovering the project.
_Avoid_: Project key, container tuple, moat selection

**Project root**:
The canonical absolute path of a project as discovered on entering a **host devshell**, preferring the git repository root and otherwise the nearest ancestor containing a flake. It determines the **project id** and is the only host path available inside the **moat container**.
_Avoid_: Workspace, repo root, project directory

**Project id**:
The identifier derived from a project's canonical **project root** that distinguishes projects and checkouts. Together with the root's name, it determines the **moat container** name.
_Avoid_: Hash, slug, project key

**Base image**:
An optional project-supplied image beneath the **moat image** that provides container-level filesystem content and tools not belonging in **host packages** or the **moat devshell**.
_Avoid_: Parent image, upstream image, base layer, root filesystem

**Moat image**:
The image used to create a **moat container**, providing Nix and nix-moat itself along with minimal bootstrap tools, but none of the project's packages or source. It sits above an optional **base image**. Its immutable derivation and store identity are part of the **container fingerprint**, so rebuilding it, including through a **base image** or nix-moat change, recreates the container automatically while preserving a valid **moat devshell cache**.
_Avoid_: Docker image, container image

### Configuration and lifecycle

**Control configuration**:
The project configuration consumed by `moat-ctl` for lifecycle operations.
_Avoid_: Lifecycle configuration

**Host packages**:
The project's own packages available only in the **host devshell**. They follow nix-moat's built-in commands, **explicit command wrappers**, and **runtime command wrappers** on the search path, so a runtime **command wrapper** can shadow a same-named host package.
_Avoid_: System packages, local tools

**Command wrapper**:
An executable in the **host devshell** that runs a command in the **moat devshell** through the **moat client**, forwarding the caller's arguments verbatim. A command wrapper is either an **explicit command wrapper** or a **runtime command wrapper**.
_Avoid_: Alias, shim, wrapper shell, outer shell

**Explicit command wrapper**:
A **command wrapper** explicitly defined by the project. Its definition also contributes a **command-wrapper package** to the **moat devshell**.
_Avoid_: Explicit host wrapper, host wrapper

**Runtime command wrapper**:
A **command wrapper** made available by the **moat launcher** from a usable binary in a **command-wrapper package**. Runtime command wrappers rank behind built-in commands and **explicit command wrappers** and ahead of **host packages** and base commands.
_Avoid_: Package wrapper, generated wrapper

**Command-wrapper package**:
A package contributed to the **moat devshell** by a command-wrapper definition, whose usable binaries may become **runtime command wrappers**.
_Avoid_: Contributed package, wrapper package

**Moat devshell name**:
The selector for the **moat devshell**. It is not part of the **container fingerprint** or the **moat devshell fingerprint**, so changing it reuses the container and cache; deleting the **moat devshell cache** and restarting the container is required to regenerate the **moat devshell environment**.
_Avoid_: Devshell output, shell name

**Host shellHook**:
Project-provided setup commands for the **host devshell**.
_Avoid_: Host hook, post-start script

**Watch files**:
Project-root-relative paths whose existence and content determine the **moat devshell fingerprint**, and therefore whether the **moat devshell cache** is current and a running **moat server**'s **moat devshell environment** must refresh. They do not affect the **container fingerprint** or container recreation. With no watch files there is no fingerprint, so the cache is always stale and every host entry refreshes the **moat devshell environment**, while the container remains current unless its own **container fingerprint** is outdated.
_Avoid_: Watched files, watch list, tracked files

**Podman creation options**:
Extra options passed to Podman when creating a **moat container**, beyond nix-moat's managed creation options. Relative host paths in them resolve from the **project root**. They are hashed verbatim and in configured order as part of the **container fingerprint**, so reordering, editing, or duplicating entries recreates the container while preserving a valid **moat devshell cache**.
_Avoid_: Podman flags, extra args, container options

**Moat devshell fingerprint**:
A value derived from the **watch files** and their existence and content, recorded in **moat devshell cache** metadata and the project-local launcher configuration file to determine whether the cache and the **moat devshell environment** loaded by a running **moat server** are current. It ignores the ordering and exact duplicates of **watch files** and the **moat devshell name**; it is absent when there are no watch files, and absence never matches. It is not stored on or compared against the **moat container**.
_Avoid_: Watch hash, file checksum

**Manual teardown**:
The explicit removal of a project's **moat container**, preserving the **moat devshell cache**, after which the next **host devshell** entry creates a fresh container. It is the container escape hatch: use it to discard container state or to replace an incompatible **moat server**. Changes to the **moat image**, **Podman creation options**, or **Log level** do not require it. A changed **moat devshell name** and devshell inputs not covered by **watch files** require deleting the **moat devshell cache** and restarting the container.
_Avoid_: Reset, rebuild, cleanup

### Release

**Release archive**:
The deterministic archive of the nix-moat executables published for a **Release tag**, whose content hash identifies the exact bytes used for **Prebuilt binaries**.
_Avoid_: Tarball, release asset, bundle

**Release tag**:
The immutable tag `v<version>` matching the package version that identifies a published nix-moat release.
_Avoid_: Version tag, release marker

**Prebuilt binary**:
A nix-moat executable downloaded from the **Release archive** for a **Release tag** instead of being compiled locally.
_Avoid_: Binary artifact, released executable
