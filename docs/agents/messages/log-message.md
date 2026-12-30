# Log Messages

A **Log message** is one operational event written by the **moat server** to the **moat container**'s stderr, where the container runtime collects it. A **Log message** records what a command or **moat server** process did. It is not a user-facing error message, a **State message**, a durable audit log, or a stable machine interface.

## Format

Write each event as one line in one of these forms:

```text
<timestamp> <LEVEL> moat-server: <event>
<timestamp> <LEVEL> moat-server: command <id>: <event>
```

- Keep the fixed fields in this order: timestamp, one space, level, one space, literal `moat-server:`, optional command field, one space, event.
- For anything about a **forwarded command**, insert `command <id>:` between `moat-server:` and `<event>`.
- Write the timestamp in UTC as RFC 3339 with millisecond precision, such as `2026-01-02T03:04:05.123Z`. Take the timestamp when the line is recorded, not when the command or request started.
- Write the level as `ERROR`, `WARNING`, or `INFO`.
- Write the event in lowercase, naming what happened and its relevant values. End the line after the event. Do not add a trailing period, decoration, thread name, or stack trace.
- Assign a command ID once when the **forwarded command** is accepted. Keep the ID unique within that **moat server** process and include it on every later line for that command until cleanup finishes.
- Write one complete UTF-8 line ending in a newline.
- Keep line order and timestamps consistent with each other.

## Emission

The configured minimum **Log level** determines which **Log messages** are written. Threshold filtering belongs to the central log-writing path in the **moat server**; call sites pass a complete line with an explicitly assigned level and must not check the configured threshold or suppress lines locally.

- The valid minimum levels are `error`, `warning`, and `info`, corresponding to the `ERROR`, `WARNING`, and `INFO` line levels and ordered `ERROR` > `WARNING` > `INFO`.
- Write a line only when its level is at or above the configured minimum: `info` emits `INFO`, `WARNING`, and `ERROR`; `warning` emits `WARNING` and `ERROR`; `error` emits only `ERROR`. Do not write filtered lines at all.
- Filtering affects only **Moat server** **Log messages**. It does not affect **State messages**, user-facing error messages, **Moat launcher** output, or **forwarded command** behavior, streams, or protocol exchanges.
- A condition earns a line independently of the configured minimum **Log level**. Assign its level by cause and let the central logger decide whether it is written.
- Do not reclassify an event's level because of the configured minimum **Log level**.

### Levels

Use only these three levels:

- `ERROR`: the **moat server** failed at work it owns, or cleanup is incomplete.
- `WARNING`: the **moat server** handled an unexpected external or **moat client** condition, or forced cleanup.
- `INFO`: expected **moat server** and command lifecycle events, including start failures caused by the requested working directory or executable.
- Select the level by who or what caused the condition, not only by severity. Log a user's missing working directory as an `INFO` command outcome even though the command failed. Log malformed **moat client** traffic as a `WARNING` even when the **moat server** rejects it cleanly.
- Do not add another level such as `DEBUG`.

### Events

An event earns a **Log message** when it is a **server-owned boundary, change, or handled failure**: the **moat server** starts or ends work it owns, changes that work, or handles an unexpected condition. Log it once, at the point the server decides the outcome—not where the condition is observed, propagated, or repeated.

- A condition and its consequence are one event; log them on one line. Log a later, independent escalation on its own line.
- Another line that already implies the condition replaces a **Log message** for it. Successful internal steps and intermediate steps of one recovery therefore stay silent.
- Do not repeat an error at an outer layer.

### Delivery

- Treat logging as best-effort. A log write failure must not fail a command, alter a protocol response, or stop the **moat server**.
- Ignore log write errors.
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
