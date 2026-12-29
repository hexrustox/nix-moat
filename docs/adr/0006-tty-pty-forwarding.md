# TTY and PTY forwarding between moat client and moat server

A **forwarded command** runs in non-TTY stream mode or **TTY mode**. The **moat client** selects **TTY mode** automatically when its stdin and stdout are terminals and allows forcing or disabling it. In **TTY mode** the **moat server** allocates a **PTY** as the child's controlling terminal and standard streams, merging stdout and stderr into one terminal stream. Terminal state is deliberately asymmetric: the client puts local terminal stdin into raw mode while the server **PTY** keeps default cooked termios, and no termios is forwarded, so programs inside the **moat container** manage their own terminal state independently. The client restores local terminal state on every exit, failure, broken-pipe, signal, and job-control stop path and re-enters raw mode after resume. Window-size updates use a dedicated control frame that bypasses flow control, keyboard signals are interpreted by the **PTY** line discipline, and stdin EOF writes the **PTY**'s current `VEOF` character once rather than closing the shared master. Implicit forwarding of the host `TERM` applies only to **TTY mode**. The protocol version is bumped with strict equality and no negotiation or capability layer; incompatible servers require **manual teardown**.

## Considered Options

- **Forward or mirror termios between client and server.** Rejected because it couples host and container settings, conflicts with programs changing the server **PTY**, and a single remote `VEOF` is enough for stdin EOF.
- **Keep protocol version 1 or add compatibility negotiation.** Rejected because version 1 peers do not understand **TTY mode** or window-size frames, and strict equality turns mismatches into an explicit **manual teardown** remedy.
- **Keep stderr as a separate channel or allocate separate PTYs in TTY mode.** Rejected because a real terminal presents one merged stream and a **PTY** has one master.
- **Intercept keyboard signal characters in the client.** Rejected because raw mode should pass bytes transparently and the **PTY** line discipline owns terminal job control.
- **Represent resize as a forwarded `SIGWINCH` or derive dimensions on the server.** Rejected because the client owns the local terminal and the server has no size source; a dedicated frame carries dimensions atomically and rejects the ambiguous signal path.
- **Close or half-close the PTY input side on stdin EOF.** Rejected because the shared master would end output forwarding; writing the current `VEOF` once lets output drain, at the cost that non-canonical programs may see that character as input.
- **Forward `TERM` in stream mode, add a terminal crate, or forward pixel dimensions.** Rejected because stream mode stays unchanged, system terminal APIs suffice, and rows and columns cover terminal layout.

## Consequences

- Interactive programs work in **TTY mode**, while stream mode keeps separate stdout and stderr and unchanged pipeline behavior.
- Local terminal state is restored on all exits and resumes, while remote terminal changes stay local to the **PTY**.
- In **TTY mode** command stderr is merged into terminal output; client diagnostics still use stderr and misplaced TTY frames are rejected per connection.
- Old servers are incompatible with the new protocol and require **manual teardown**, preserving the cache; old clients are rejected without executing malformed commands.
- A **PTY** allocation failure is isolated to its connection, while process cleanup, reaping, and log restrictions match stream mode.
