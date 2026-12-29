# Server-start handshake for host devshell entry

Entering a **host devshell** that starts or recreates a **moat container** blocks `moat-ctl` until the **moat server** is listening, so the **moat client** is never used before the server can accept commands. `moat-ctl` owns the **startup handshake socket** under `.nix-moat/` and never touches the **moat devshell cache** or the server's command channel. The **moat launcher** reports **State messages** over that socket while waiting, and the **moat server** announces readiness only after binding its command socket. While waiting, `moat-ctl` also watches container exit so a failed start fails promptly with the container's exit status and a logs hint instead of timing out. A versioned container label gates waiting: containers without it keep legacy non-blocking start until recreated, and starting a container outside a host devshell remains possible. Waiting has no timeout for a live container; Ctrl-C and stale-socket recovery are the escape paths, and acquisition is serialized by probing the published socket under an advisory lock on `.nix-moat/` rather than with a separate lock file.

## Considered Options

- **Have the launcher notify before executing the server.** Rejected because the server may not be listening yet when `moat-ctl` returns.
- **Use a dedicated lock file as the ownership marker.** Rejected in favor of atomically publishing an already-listening socket and probing whether an existing socket is served.
- **Wait unconditionally for all containers.** Rejected because older images cannot notify and already-running containers do not start a new server.
- **Block manual `podman start` when no `moat-ctl` is listening.** Rejected because starting the container outside the host devshell should remain possible.

## Consequences

- Host devshell entry can block for the full cache generation or restore, with launcher **State messages** relayed to the host devshell without changing **moat server** ownership of container stderr.
- A concurrent waiting `moat-ctl` exits 1; a failed acquisition in `restart` happens before mutating a running container; a crashed `moat-ctl` leaves a stale socket that the next invocation replaces.
- If the launcher or server fails before notifying, the wait reports the container exit promptly instead of waiting for a timeout, and a wait-command failure is reported as a failure rather than a container status.
