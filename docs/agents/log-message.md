# Log Messages

`moat-server` writes operational logs to the **moat container**'s stderr, where the container runtime collects them. Logs are a server-side record of what commands and server processes did, not user-facing diagnostics, **State messages**, a durable audit log, or a stable machine interface. Follow [error-message.md](error-message.md) for failures shown to a user and [state-message.md](state-message.md) for progress.

## Format

One event is one line:

```text
<timestamp> <LEVEL> moat-server: <event>
<timestamp> <LEVEL> moat-server: command <id>: <event>
```

- Write the timestamp in UTC as RFC 3339 with millisecond precision, such as `2026-12-26T17:12:03.123Z`. Take it when the line is recorded, not when the command or request started.
- Write the level as `ERROR`, `WARNING`, `INFO`, or `DEBUG`.
- Put the literal prefix `moat-server:` immediately after the level.
- Add `command <id>:` for anything about a **forwarded command**. A command ID is assigned once when the command is accepted, is unique within that server process, and appears on every later line for that command until cleanup finishes.
- Write the event in lowercase, naming what happened and its relevant values. End the line after the event: no trailing period, decoration, thread name, or stack trace.
- Keep the fixed fields in the order shown. Take the timestamp under the same lock that serializes writes so line order and timestamps agree.

Write one complete UTF-8 line ending in a newline through the shared log sink.

## Levels

The level is part of each line, not a filter or a configuration setting. Every emitted line is written.

- `ERROR`: the server failed at work it owns, or cleanup is incomplete. Examples include startup failure, a lost child reaper, a failed socket removal, or a process-group signal that failed.
- `WARNING`: an unexpected external or client condition was handled, or the server had to force cleanup. Examples include rejected or incompatible connections, invalid client traffic, liveness timeouts, and `SIGKILL` escalation after a process group ignored `SIGTERM`.
- `INFO`: expected server and command lifecycle events. This covers readiness, shutdown signals, accepted commands, command outcomes, and start failures caused by the requested working directory or executable.
- `DEBUG`: optional diagnostic detail that is not needed to explain an error or warning. No required lifecycle event uses `DEBUG`; do not emit it during normal operation.

These labels describe who or what caused the condition, not just its severity. A user's missing working directory is an `INFO` command outcome even though the command failed. A client that sends malformed traffic is a `WARNING` even if the server rejects it cleanly.

## When to Log

Log these events:

- **Server lifecycle:** once when the server is ready to accept commands, and once when shutdown starts, with the received signal. A failure that prevents startup is logged once at the top level.
- **Command acceptance:** once for every accepted **forwarded command**, after its frame is decoded and it receives an ID. Include the working directory and every argument.
- **Command outcome:** once for every accepted command, after its outcome is known and server-side cleanup has finished. Record the exit status, terminating signal, start failure, disconnect, liveness timeout, or shutdown termination. This is required even when the client also receives the result.
- **Rejected connections:** once when a connection is rejected before a command is accepted, with the reason. A clean EOF or probe before any frame is normal and stays silent.
- **Cleanup intervention:** only when ordinary cleanup does not suffice or fails. Log escalation, a process group that remains after `SIGKILL`, escaped descendants that require server cleanup, and a stopped child reaper.
- **Internal failures:** once where handling is decided, such as failing to start a thread the server needs.

Do not log:

- Successful connection setup, clean disconnects before a command, probes and pongs, credit updates, and normal signal delivery.
- Record normal process exit and signal termination only in the command outcome line.
- Successful cleanup, expected `ESRCH` when signaling, or each step of a cleanup sequence.
- An error again at an outer layer. Log the condition where the server decides how to handle it, not where it is returned or propagated.

One condition and its consequence are one line. For example, a failed write to a vanished client becomes the command's disconnect outcome, not a separate write-failure line followed by a termination line. A later, independent cleanup escalation earns its own line.

## What to Include

Include the operation, its object, the fixed fields above, and the cause of a failure. Include relevant validated values such as an exit code, signal number, protocol version, command ID, or process group ID. Include the command's working directory and arguments because the container log is the server-side record of what ran. Arguments are therefore log-visible: secret values belong in environment overrides or files, not command arguments.

Never include environment names or values, command stdin, command stdout or stderr, protocol payloads, frame contents, or raw malformed input. Do not echo data from the wire merely because it failed validation. Render paths, arguments, and error text produced from them as values rather than interpolating them directly into the message.

All such values are untrusted bytes. Render literal values with single quotes per [quoting-in-messages.md](quoting-in-messages.md), switching to double quotes for a single quote per that convention. Within a log value, escape backslashes, control characters, and non-UTF-8 bytes so the line stays single-line and cannot introduce terminal control sequences. Limit each finished line to 4096 bytes including its newline; truncate the detail at a character boundary and mark it as truncated while keeping the timestamp, level, prefix, command ID, and failing operation.

## Logging Discipline

Logging is best-effort and never changes behavior: a log write failure must not fail a command, alter a protocol response, or stop the server. Render the event and its values before acquiring the log lock; add the timestamp and write the complete line while holding it. Ignore write errors, and never log from a signal handler or while holding a lock needed to make progress. Do not use logs as the only handling for a condition.

For example:

```text
2026-12-26T17:12:03.123Z INFO moat-server: listening on '.nix-moat/server.sock'
2026-12-26T17:12:03.456Z INFO moat-server: command 7: accepted 'cargo' 'test' in '/project'
2026-12-26T17:12:04.006Z INFO moat-server: command 7: exited with status 0
2026-12-26T17:12:05.117Z WARNING moat-server: rejected connection: client protocol version 1 does not match server version 2
2026-12-26T17:12:06.250Z INFO moat-server: command 8: accepted 'cargo' 'run' in '/missing'
2026-12-26T17:12:06.251Z INFO moat-server: command 8: failed to start: cannot change directory to '/missing': No such file or directory
2026-12-26T17:12:07.300Z WARNING moat-server: command 9: process group 1234 did not exit after SIGTERM; sent SIGKILL
2026-12-26T17:12:07.301Z WARNING moat-server: command 9: terminated after liveness timeout; client did not answer probe
2026-12-26T17:12:10.000Z INFO moat-server: shutting down on signal 15
2026-12-26T17:12:10.010Z ERROR moat-server: failed to remove command socket '.nix-moat/server.sock': Permission denied
```
