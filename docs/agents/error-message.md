# Error Messages

User-facing failures written to stderr follow:

```text
<tool>: <summary>: <cause>
<stderr>
<tool>: hint: <remedy>
```

`<tool>` is the invoked program name, such as `moat`. The `<stderr>` block and `hint:` line are optional.

- Write the summary as a lowercase phrase naming the failing operation and its object: path, command, socket, or environment variable. Use `cannot <action> <object>` or `invalid <object>` as appropriate.
- Append the underlying cause once. Do not chain repeated `failed to` phrases.
- Keep captured external-command stderr out of the cause. Name the operation in the summary and the tool and status in the cause, such as `'<program>' exited with status <code>` or `'<program>' terminated by signal <signal>`. For a program that cannot be spawned, use the operation summary and the operating-system error as the cause.
- Print captured external-command stderr verbatim after the main diagnostic and before any hint. Preserve its line breaks, indentation, and surrounding newlines; omit the block only when stderr is completely empty. If stderr does not end with a newline and a hint follows, insert a newline before the hint.
- Add a `hint:` line only when there is a concrete remedy. Hints may include runtime values and render on their own line.
- Omit the trailing period.
- Quote literal values per [quoting-in-messages.md](quoting-in-messages.md).
- Write errors to stderr and keep stdout for data. Exit 1 for runtime failure and 2 for usage errors.
- Format the prefix, raw stderr, hint, and any future color only at the CLI boundary. Keep internal errors plain.
- Omit color, decoration, and stack traces. `moat-server` operational logs are not user-facing diagnostics.

## Structured failures

Use the library's shared `failure` types for user-facing failures:

- Build failures only through `Failure::cannot` and `Failure::invalid`, which use the only approved summary shapes. In debug builds the summary constructors reject empty fields, an action that does not start with a lowercase letter, and trailing periods.
- Attach a cause with `Failure::cause`, or the cause and captured stderr together for a failed external command with `Failure::command_failure`. Use `Detail` for plain non-I/O detail text and `CommandFailure` for an external command's exit status or signal. Spawn failures combine the operation summary with the operating-system error as the cause.
- Attach owned remedy text with `Failure::hint`, captured stderr with `Failure::stderr`, and usage exit kind with `Failure::usage`.
- Use `quote` for literal values instead of hand-formatting quotes.
- A failure's plain `Display` renders only the summary and optional cause, and `Error::source` exposes the cause. Each binary's boundary renders the invoked binary name prefix, raw stderr, and hint in order and maps the exit kind to status 1 or 2.

## Exceptions

- `moat-server` operational logs are not user-facing diagnostics. Leave server logging and server-shared `io::Result` helpers unchanged.
- The embedded bash bootstrap in `moat-launcher` is an `exec`-based shell exception. Format its source-failure diagnostic manually to match this convention, including the `moat-launcher:` prefix, quoting for the sourced path, and the exit status. The launcher does not pre-check or format a missing-server diagnostic: the **moat image** supplies the server, and a missing or unexecutable configured server fails when the bootstrap executes it. Do not add a cache-regeneration hint for that failure.

For example:

```text
moat: cannot connect to socket '/run/user/1000/nix-moat/moat.sock': No such file or directory
moat: hint: start the moat devshell to launch the server
```

```text
moat: cannot start container 'app': 'podman' exited with status 125
Error: creating container: image not found
moat: hint: check the podman image configuration
```
