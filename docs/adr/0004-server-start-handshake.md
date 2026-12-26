# Server-start handshake for host devshell entry

Entering a **host devshell** that starts or recreates a **moat container** blocks `moat-ctl` until the **moat server** is listening, so the **moat client** is not used before the server can accept commands. The waiting `moat-ctl` owns the **startup handshake socket** at `.nix-moat/startup.sock` and keeps the ADR 0001 ownership boundary: it never reads or modifies the **moat devshell cache** or the server's command socket.

The **startup handshake socket** carries one framed message per connection: a one-byte message kind, a little-endian 32-bit payload length, and the payload bytes, bounded to a maximum payload of 4096 bytes. Kind `0x01` is a **moat launcher** state message whose payload is non-empty single-line UTF-8 with no newline or carriage return; kind `0x02` is the **moat server** ready message whose payload must be empty. The shared startup-handshake module owns frame encoding, decoding, validation, and constants so all binaries agree on the contract.

`moat-ctl` advertises support with the container label `nix-moat.startup-handshake` set to `v2`. It waits only when creating a container or starting a stopped current container that carries `v2`; a current container that is already running returns immediately, and a stopped `v1` or unlabeled container retains legacy start-without-waiting behavior. Before any container stop, removal, creation, or start, `moat-ctl` creates `.nix-moat/` and its `.gitignore`, binds and listens on a unique temporary socket path, and atomically publishes it as `.nix-moat/startup.sock` without replacing an existing entry. Acquisition is serialized with an advisory lock on the `.nix-moat/` directory rather than a lock file, so probing and stale removal cannot race another `moat-ctl`. If publication finds an existing path, it probes that path: a successful connection means another `moat-ctl` is already waiting and exits 1, a refused connection on a socket inode marks a stale socket that is removed and replaced, and a non-socket path fails without deletion. Empty probe connections are ignored by the waiting listener.

After binding and securing its command socket, the **moat server** connects to `.nix-moat/startup.sock` and sends the framed ready message; missing listeners and failed sends are ignored so a container started outside a **host devshell** still runs. The listener treats a clean EOF or read timeout before any frame byte as an ignorable probe. Once frame bytes begin, truncation, timeout, an unknown kind, an oversized frame, an invalid launcher state payload, or a non-empty ready payload fails the handshake with the `cannot verify server-start handshake` summary and a safe printable reason that does not echo raw bytes or control characters. A complete ready frame completes the handshake even if the peer keeps the connection open. On success or pre-wait failure, `moat-ctl` removes the startup socket. Waiting has no container-exit detection or timeout yet: **TODO** detect a container exiting before the handshake so failure does not require interrupting `moat-ctl`; Ctrl-C and stale-socket recovery on the next invocation are the current recovery path.

## Considered Options

- **Notify from `moat-launcher` before `exec_server`.** Rejected because the server may not be listening yet when `moat-ctl` returns.
- **Use a dedicated lock file as the ownership marker.** Rejected in favor of probing whether an existing socket is listened on, atomically publishing an already-listening socket, and serializing acquisition with an advisory lock on the `.nix-moat/` directory.
- **Unconditionally wait for all containers.** Rejected because older images cannot notify and already-running containers do not start a new server; the handshake label gates compatibility.
- **Block manual `podman start` when no `moat-ctl` listens.** Rejected because starting the container outside the host devshell should remain possible.

## Consequences

- Host devshell entry can block for the full **moat devshell cache** generation or restore on a server start.
- A concurrent `moat-ctl` for the same project exits 1 while the first is waiting; a crashed `moat-ctl` leaves a stale socket that the next invocation replaces.
- Containers without the `nix-moat.startup-handshake=v2` label, including `v1` containers, keep the old non-blocking start behavior until they are recreated.
- If the launcher or server fails before notifying, the waiting `moat-ctl` currently does not fail on its own; this is recorded as a TODO rather than a timeout.
