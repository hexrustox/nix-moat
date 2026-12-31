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
The persistent rootless Podman container that holds a project's **moat**. nix-moat replaces it automatically when its **moat devshell fingerprint** is outdated, preserving the **moat devshell cache** but discarding container state; changing the **Log level** (`logLevel`), **moat devshell name**, or **Podman creation options** instead requires **manual teardown**, and changing the name also requires deleting the cache.
_Avoid_: Pod, VM, sandbox

### Devshells and processes

**Host devshell**:
The devshell entered on the **host** for a project, providing the **moat client** and **command wrappers** alongside the project's own **host packages** and setup. Entering it establishes the project's **project identity** and ensures the **moat container** is running before commands are forwarded into the **moat devshell**.
_Avoid_: Outer shell, wrapper shell

**Moat devshell**:
The project-defined devshell selected by the **moat devshell name** and run inside the **moat container**, providing the environment and packages for **forwarded commands** but not the **moat server**. It is evaluated from the **evaluation snapshot**, and its selector does not affect the **moat devshell fingerprint**.
_Avoid_: Inner devshell, container shell

**Moat launcher**:
The process started inside the **moat container** that prepares the **moat devshell** before the **moat server** runs. It restores or regenerates the **moat devshell cache** and makes **runtime command wrappers** available, reporting progress as **State messages**.
_Avoid_: Entrypoint, wrapper, cache manager

**Moat devshell cache**:
The project-scoped cache of the **moat devshell** environment, owned by the **moat launcher** and preserved across **moat container** recreation and **manual teardown**. It is valid when it matches the **moat devshell fingerprint**, does not depend on the **moat devshell name**, and is regenerated when stale or deleted.
_Avoid_: Devshell snapshot, environment blob, Nix store cache

**Evaluation snapshot**:
A frozen copy of the project's source and configured **watch files** used to evaluate the **moat devshell** and compute the **moat devshell fingerprint**. With no **watch files**, there is no fingerprint and the cache is always regenerated.
_Avoid_: Watch snapshot, source cache, live worktree copy

**Moat client**:
The host-side executable that sends one **forwarded command** to the **moat server** and connects the invoking process's streams, terminal, signals, and exit outcome to it. It selects **TTY mode** automatically for terminal invocations, allows forcing or disabling it, and requires **manual teardown** when the **moat server** is incompatible.
_Avoid_: CLI, wrapper, proxy

**Moat server**:
The foreground process inside the **moat container** that accepts concurrent **forwarded commands** and runs each in the **moat devshell** environment. It forwards streams, signals, and exit outcomes, provides a pseudo-terminal for **TTY mode**, and cleans up each command's processes before returning the outcome.
_Avoid_: Daemon, agent, runner

**Server-start handshake**:
The exchange over the **startup handshake socket** by which the **moat launcher** reports **State messages** and the **moat server** announces readiness to a waiting `moat-ctl`. `moat-ctl` relays those messages to the **host devshell** while waiting for readiness.
_Avoid_: Health check, readiness probe

**Server-start wait**:
The host-side wait in `moat-ctl` for the **server-start handshake** after starting a **moat container**, while also watching for container exit. It succeeds when readiness is observed before exit and fails with the container's exit status if the container exits first.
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
The configured minimum level for emitted **Log messages**, one of `error`, `warning`, or `info`, corresponding to the **Log message** levels ordered `ERROR` > `WARNING` > `INFO`. It acts only as a threshold on **Moat server** **Log messages**; it does not change event classification or affect **State messages**, user-facing error messages, **Moat launcher** output, or **forwarded command** behavior. The **moat server** applies the threshold centrally to every **Log message**: emitters assign each line's level by cause and do not check the threshold or suppress qualifying lines locally. The threshold is recorded when the **moat container** is created, so changing `logLevel` on an existing **moat container** takes effect only after **manual teardown**.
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
The image used to create a **moat container**, providing Nix and nix-moat itself along with minimal bootstrap tools, but none of the project's packages or source. It sits above an optional **base image**.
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
The selector for the **moat devshell**. It is not part of the **moat devshell fingerprint**, so changing it requires **manual teardown** and deleting the **moat devshell cache**.
_Avoid_: Devshell output, shell name

**Host shellHook**:
Project-provided setup commands for the **host devshell**.
_Avoid_: Host hook, post-start script

**Watch files**:
Project-root-relative paths whose existence and content determine the **moat devshell fingerprint**, and therefore whether the **moat container** is current and the **moat devshell cache** applies. With no watch files there is no fingerprint, so the container is always recreated and the cache is always stale.
_Avoid_: Watched files, watch list, tracked files

**Podman creation options**:
Extra options passed to Podman when creating a **moat container**, beyond nix-moat's managed creation options. Relative host paths in them resolve from the **project root**.
_Avoid_: Podman flags, extra args, container options

**Moat devshell fingerprint**:
A value derived from the **watch files** and their existence and content, recorded on a **moat container** and in **moat devshell cache** metadata to determine whether each is current. It ignores the ordering and exact duplicates of **watch files** and the **moat devshell name**; it is absent when there are no watch files, and absence never matches.
_Avoid_: Watch hash, file checksum

**Manual teardown**:
The explicit removal of a project's **moat container**, preserving the **moat devshell cache**, after which the next **host devshell** entry creates a fresh container. It is the escape hatch for changes not captured by **watch files**, such as changes to **Podman creation options**, the **Log level** (`logLevel`), the **moat image**, or nix-moat itself, and changing the **moat devshell name** also requires deleting the cache.
_Avoid_: Reset, rebuild, cleanup

### Release binaries

**Prebuilt binary**:
One of the four nix-moat executables (`moat`, `moat-ctl`, `moat-launcher`, `moat-server`) published in a **release archive** and consumed by default instead of compiled from the consuming checkout. It targets `x86_64-linux`, is dynamically linked against glibc and libgcc, and is packaged against the consumer's runtime libraries.
_Avoid_: Released executable, downloaded binary

**Release archive**:
The deterministic gzip-compressed tar archive `nix-moat-<version>-x86_64-linux.tar.gz` containing exactly `bin/moat`, `bin/moat-ctl`, `bin/moat-launcher`, and `bin/moat-server` with no bundled shared libraries, fetched as a fixed-output input pinned by the **release manifest** hash.
_Avoid_: Release tarball, binary bundle

**Local compilation**:
The opt-in binary source selected by `localCompile = true` and a caller-provided `rustOverlay` that builds the four nix-moat executables from source against the consumer's Nixpkgs and Rust toolchain instead of using the **release manifest**.
_Avoid_: Source build, compiling from checkout

**Release manifest**:
The checked-in `release/manifest.json` recording a release's version, target, download URL, **release archive** SHA-256 SRI hash, **source fingerprint**, and **runtime-library boundary** requirements. It has no channel field; its URL tag carries the beta or stable channel.
_Avoid_: Manifest file, release metadata

**Source fingerprint**:
The SHA-256 digest of `Cargo.toml`, `Cargo.lock`, `src/**`, `lib/**`, and `flake.nix`, shared by Nix evaluation and release tooling to ensure **prebuilt binaries** match the checkout. It excludes the **release manifest**, documentation, tests, smoke-test material, developer flake inputs, release tooling, and CI files.
_Avoid_: Source hash, build hash

**Release baseline**:
The pinned older supported Nixpkgs and Rust environment in `release/flake.lock` used to build **prebuilt binaries**, independent of the development Nixpkgs. It sets the minimum glibc/libgcc runtime versions and required sonames recorded in the **release manifest**.
_Avoid_: Release Nixpkgs, build baseline

**Runtime-library boundary**:
The requirement that a consumer Nixpkgs provides glibc and libgcc at or above the versions in the **release manifest** and provides every required soname, with the ELF interpreter and RPATH rewritten to those consumer libraries. Violations fail prebuilt selection with **local compilation** guidance.
_Avoid_: ABI boundary, glibc check

**Release tag**:
An immutable Git tag naming a release: `v<version>-beta.1` for a beta or `v<version>` for a stable release, where `<version>` matches `Cargo.toml`. Each version has at most one beta tag; a replacement beta uses a new version.
_Avoid_: Version tag, release marker

**Stable promotion**:
The local operation that verifies the published beta asset matches the **release manifest** hash, changes only the manifest URL from the beta tag to the stable tag, commits the manifest, and creates the stable **release tag**. The **release archive** bytes, hash, **source fingerprint**, and runtime requirements remain unchanged.
_Avoid_: Stable release, beta conversion
