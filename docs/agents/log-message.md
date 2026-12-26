# Log Messages

A log message is one operational event written by the **moat server** to the **moat container**'s stderr, where the container runtime collects it. A log message records what a command or **moat server** process did. It is not a user-facing error message, a **State message**, a durable audit log, or a stable machine interface.

## Format

Write each event as one line in one of these forms:

```text
<timestamp> <LEVEL> moat-server: <event>
<timestamp> <LEVEL> moat-server: command <id>: <event>
```

- Keep the fixed fields in this order: timestamp, one space, level, one space, literal `moat-server:`, optional command field, one space, event.
- For anything about a **forwarded command**, insert `command <id>:` between `moat-server:` and `<event>`.
- Write the timestamp in UTC as RFC 3339 with millisecond precision, such as `2026-01-02T03:04:05.123Z`. Take the timestamp when the line is recorded, not when the command or request started.
- Write the level as `ERROR`, `WARNING`, `INFO`, or `DEBUG`.
- Write the event in lowercase, naming what happened and its relevant values. End the line after the event. Do not add a trailing period, decoration, thread name, or stack trace.
- Assign a command ID once when the **forwarded command** is accepted. Keep the ID unique within that **moat server** process and include it on every later line for that command until cleanup finishes.
- Write one complete UTF-8 line ending in a newline through the shared log sink.
- Take the timestamp under the same lock that serializes writes so line order and timestamps agree.

## Emission

Do not use the level as a filter or configuration setting. Emit every line with one of these levels.

### Levels

- `ERROR`: the **moat server** failed at work it owns, or cleanup is incomplete. Examples include startup failure, a lost child reaper, a failed socket removal, and a failed process-group signal.
- `WARNING`: the **moat server** handled an unexpected external or **moat client** condition, or forced cleanup. Examples include rejected or incompatible connections, invalid client traffic, liveness timeouts, and `SIGKILL` escalation after a process group ignored `SIGTERM`.
- `INFO`: expected **moat server** and command lifecycle events. This includes readiness, shutdown signals, accepted commands, command outcomes, and start failures caused by the requested working directory or executable.
- `DEBUG`: optional detail that is not needed to explain an error or warning. No required lifecycle event uses `DEBUG`; do not emit `DEBUG` during normal operation.
- Select the level by who or what caused the condition, not only by severity. Log a user's missing working directory as an `INFO` command outcome even though the command failed. Log malformed **moat client** traffic as a `WARNING` even when the **moat server** rejects it cleanly.

### Required events

- **Server lifecycle:** log once when the **moat server** is ready to accept commands, and once when shutdown starts, with the received signal. Log a failure that prevents startup once at the top level.
- **Command acceptance:** log once for every accepted **forwarded command**, after its frame is decoded and it receives an ID. Include the working directory and every argument.
- **Command outcome:** log once for every accepted **forwarded command**, after its outcome is known and server-side cleanup has finished. Record the exit status, terminating signal, start failure, disconnect, liveness timeout, or shutdown termination. Emit this line even when the **moat client** also receives the result.
- **Rejected connections:** log once when a connection is rejected before a command is accepted, with the reason. Keep a clean EOF or probe before any frame silent.
- **Cleanup intervention:** log only when ordinary cleanup does not suffice or fails. Log escalation, a process group that remains after `SIGKILL`, escaped descendants that require server cleanup, and a stopped child reaper.
- **Internal failures:** log once where handling is decided, such as failing to start a thread the **moat server** needs.

### Omitted events

- Do not log successful connection setup, clean disconnects before a command, probes and pongs, credit updates, or normal signal delivery.
- Record normal process exit and signal termination only in the command outcome line.
- Do not log successful cleanup, expected `ESRCH` when signaling, or each step of a cleanup sequence.
- Do not log an error again at an outer layer. Log the condition where the **moat server** decides how to handle it, not where it is returned or propagated.
- Combine one condition and its consequence into one line. For example, log a failed write to a vanished **moat client** as the command's disconnect outcome, not as a separate write-failure line followed by a termination line. Log a later, independent cleanup escalation on its own line.

### Delivery

- Treat logging as best-effort. A log write failure must not fail a command, alter a protocol response, or stop the **moat server**.
- Render the event and its values before acquiring the log lock. Add the timestamp and write the complete line while holding that lock.
- Ignore log write errors.
- Do not log from a signal handler or while holding a lock needed to make progress.
- Do not rely on logs as the only handling for a condition.

## Content and Values

- Include the operation, its object, the fixed fields, and the cause of a failure.
- Include relevant validated values such as an exit code, signal number, protocol version, command ID, or process group ID.
- Include a **forwarded command**'s working directory and arguments. The **moat container** log is the server-side record of what ran. Command arguments are therefore log-visible; put secret values in environment overrides or files, not command arguments.
- Never include environment names or values, command stdin, command stdout or stderr, protocol payloads, frame contents, or raw malformed input.
- Do not echo data from the wire merely because it failed validation.
- Treat paths, arguments, error text, and other values as untrusted bytes. Render them as values rather than interpolating them directly into the event.
- Within a log value, escape backslashes, control characters, and non-UTF-8 bytes so the line stays single-line and cannot introduce terminal control sequences.
- Limit each finished line to 4096 bytes including its newline. Truncate the detail at a character boundary and mark it as truncated. Keep the timestamp, level, prefix, command ID, and failing operation intact.

## Examples

```text
2026-01-02T03:04:05.123Z INFO moat-server: listening on '/path/to/server/socket'
2026-01-02T03:04:05.456Z INFO moat-server: command 7: accepted 'tool' 'check' in '/path/to/project'
2026-01-02T03:04:06.006Z INFO moat-server: command 7: exited with status 0
2026-01-02T03:04:07.117Z WARNING moat-server: rejected connection: client protocol version 1 does not match server version 2
2026-01-02T03:04:08.250Z INFO moat-server: command 8: accepted 'tool' 'run' in '/missing'
2026-01-02T03:04:08.251Z INFO moat-server: command 8: failed to start: cannot change directory to '/missing': No such file or directory
2026-01-02T03:04:09.300Z WARNING moat-server: command 9: process group 1234 did not exit after SIGTERM; sent SIGKILL
2026-01-02T03:04:09.301Z WARNING moat-server: command 9: terminated after liveness timeout; client did not answer probe
2026-01-02T03:04:10.000Z INFO moat-server: shutting down on signal 15
2026-01-02T03:04:10.010Z ERROR moat-server: failed to remove command socket '/path/to/server/socket': Permission denied
```
