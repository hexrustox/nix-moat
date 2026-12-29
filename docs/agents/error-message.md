# Error Messages

An error message is a user-facing failure written to stderr by the invoked program. Error messages report failures; they are not results or **State messages**. Write results to stdout.

## Format

Write these lines in order, omitting optional lines:

1. `<tool>: <summary>` or `<tool>: <summary>: <cause>`.
2. `<stderr>`, when the failed operation captured stderr from an external command.
3. `<tool>: hint: <remedy>`, when there is a concrete remedy.

- Write `<tool>` as the invoked program name.
- Write `<tool>:` at the start of the main line and the hint line.
- Separate each fixed field from its value with `: `.
- Keep the main line first, captured stderr second, and the hint last.
- End every generated line without a trailing period. Preserve captured stderr verbatim.
- Omit color, decoration, thread names, and stack traces.

## Emission

- Write error messages to stderr. Keep stdout for data.
- Emit one error message for a failed operation. Omit error messages on success.
- Exit 1 for a runtime failure and 2 for a usage error. The **moat client** also exits 127 for an executable spawn failure when the executable is not found (`ENOENT`), and 126 for every other executable spawn failure.
- Format the `<tool>:` prefix, captured stderr, hint, and any future color only at the CLI boundary. Keep internal errors plain.
- All nix-moat-owned environment variables use the private `__NIX_MOAT_*` namespace with no legacy aliases: `__NIX_MOAT_CLIENT_CONFIG`, `__NIX_MOAT_CTL_CONFIG`, `__NIX_MOAT_LAUNCHER_CONFIG`, `__NIX_MOAT_PROJECT_ROOT`, `__NIX_MOAT_CONTAINER`, `__NIX_MOAT_SERVER_PATH`, `__NIX_MOAT_COMMAND_WRAPPER_PACKAGES`, and `__NIX_MOAT_PROBE_TIMEOUT`. Each binary captures and removes its complete owned set at process entry before command-line parsing, subcommand dispatch, validation, or spawning a child, and validates only the values consumed by the active subcommand or branch; unused empty or malformed values are ignored, while `--help`, `--version`, and usage errors bypass application validation. Missing required values render as `invalid environment variable <name>: value is not set`; present empty values render as `invalid environment variable <name>: value is empty` before JSON or path parsing; malformed values keep their specific validation causes. The standard `PATH` remains unowned: `moat-ctl shell-hook` reads it directly for its emitted `PATH` assignment without capturing or removing it and leaves it visible to child processes. Host-provided configuration and identity failures keep the host-devshell hint and exit status 1.
- The **moat client** and `moat-ctl` command-line parsers use standard `clap` output instead of the structured error format. `--help` and `--version` print to stdout and exit 0 regardless of missing, empty, or malformed `__NIX_MOAT_CLIENT_CONFIG` and `__NIX_MOAT_PROJECT_ROOT` values. Usage errors, including missing or unknown subcommands, unknown options, and arguments passed where none are accepted, print `clap` standard stderr error or usage output and exit 2 regardless of owned environment values; malformed command-line `--env` entries are a **moat client** usage error. Forwarding requires both `__NIX_MOAT_CLIENT_CONFIG` and `__NIX_MOAT_PROJECT_ROOT`; missing or empty values, malformed configuration or project-root paths, and invalid configured `--env` specifications are structured runtime failures naming the offending variable, with a cause, the host-devshell hint, and exit status 1. `moat-ctl` requires an explicit subcommand, so bare invocation prints standard `clap` usage output to stderr and exits 2. `moat-ctl shell-hook` requires `__NIX_MOAT_CTL_CONFIG`, ignores inherited identity values, derives identity from the current directory, and after container lifecycle work succeeds prints shell-quoted `export` assignments for the **project root**, **moat container**, and `PATH`, with the `PATH` assignment prepending deduplicated `managedHostBinPaths` and the derived runtime command wrapper directory and retaining remaining entries as raw bytes including empty entries; `start`, `status`, and `restart` also require and validate the complete **control configuration**, including failing on malformed `managedHostBinPaths`, and require `__NIX_MOAT_PROJECT_ROOT` and `__NIX_MOAT_CONTAINER` with no discovery or derivation fallback; `stop`, `teardown`, and `log` require only `__NIX_MOAT_CONTAINER` and ignore **control configuration** and project root. Runtime failures still use the error format and exit 1, except for the **moat client**'s 126 and 127 spawn-failure exits.
- The **moat launcher** requires `__NIX_MOAT_LAUNCHER_CONFIG` on normal startup, defaults `__NIX_MOAT_SERVER_PATH` to `/bin/moat-server` when unset while rejecting an empty value, and ignores `__NIX_MOAT_COMMAND_WRAPPER_PACKAGES`. Its internal runtime-wrapper publication branch requires a non-empty `__NIX_MOAT_COMMAND_WRAPPER_PACKAGES` value that parses as a JSON array of absolute paths, accepting `[]`, and ignores launcher configuration and server path; each branch ignores the other branch's values, and the server bootstrap unsets launcher-owned variables before execing the **moat server**.
- The **moat server** captures and removes `__NIX_MOAT_PROBE_TIMEOUT` at startup, defaults it to 10 seconds when unset, and rejects empty or malformed values before touching the command socket; startup failures remain a single operational log line that never includes environment names or values, as described in `log-message.md`.
- `moat-ctl log` is a passthrough exception for Podman invocation outcomes: it inherits `podman logs` output streams, returns Podman's exit status unchanged including nonzero statuses and signal termination, and emits no **State messages**. Identity and validation failures still use the structured error format and exit 1; among Podman invocation outcomes, only a failure to spawn `podman` uses the structured error format and exits 1.
- **moat server** operational logs are not error messages. Leave server logging and server-shared `io::Result` helpers unchanged.
- In the embedded bash bootstrap of the **moat launcher**, format a source failure manually with the `moat-launcher:` prefix, the sourced path as the failing object, and the exit status as the cause. Do not pre-check for a missing server: the **moat image** supplies the server, and a missing or unexecutable server fails when the bootstrap executes it. Do not add a cache-regeneration hint for that failure.

## Content and Values

- Name the failing operation and its object—a path, command, socket, or environment variable—in `<summary>`.
- Write `<summary>` in lowercase. Use `cannot <action> <object>` for a failed operation and `invalid <object>` for a rejected object.
- Append the underlying cause once after `: `. Do not chain repeated `failed to` phrases.
- For a failed external command, name the operation in `<summary>` and write the tool and outcome as the cause: `'<program>' exited with status <code>` or `'<program>' terminated by signal <signal>`.
- For an external program that cannot be spawned, use the operation in `<summary>` and the operating-system error as `<cause>`.
- Write captured external-command stderr verbatim after the main line and before the hint. Preserve its line breaks, indentation, and surrounding newlines. Omit the captured stderr block only when stderr is completely empty. If captured stderr does not end with a newline and a hint follows, insert a newline before the hint.
- Write a hint only when there is a concrete remedy. Hints may include runtime values and render on their own line.
- Use established nix-moat terms for domain objects: **moat container**, **moat server**, **moat client**, **moat launcher**, **moat devshell cache**, **evaluation snapshot**, **host devshell**, and **startup handshake socket**.

### Structured failures

- Build user-facing failures through `Failure::cannot` and `Failure::invalid`, which produce the only approved summary shapes. In debug builds, the summary constructors reject empty fields, an action that does not start with a lowercase letter, and trailing periods.
- Attach a cause with `Failure::cause`. For a failed external command, attach the cause and captured stderr together with `Failure::command_failure`. Use `Detail` for plain non-I/O detail text and `CommandFailure` for an external command's exit status or signal.
- Attach remedy text with `Failure::hint`, captured stderr with `Failure::stderr`, and the usage exit kind with `Failure::usage`.
- For a spawn failure, keep the structured error format and combine the operation summary with the operating-system error as the cause. In the **moat client**, map `ENOENT` to exit 127 and every other spawn error to exit 126 with `Failure::with_exit_code`.
- Render a failure's plain `Display` as the summary and optional cause only. Expose the cause through `Error::source`.
- Render the invoked binary name prefix, captured stderr, and hint in that order at each binary's boundary. Map the exit kind to status 1 or 2. Use an explicit `Failure::with_exit_code` override only for the **moat client**'s 126 and 127 spawn-failure exits.

## Examples

```text
tool: cannot open file '/path/to/input': Permission denied
tool: hint: check that the file exists and is readable
```

```text
tool: cannot start moat container 'example': 'podman' exited with status 125
Error: image not found
tool: hint: check the moat image configuration
```

```text
tool: cannot execute 'helper': No such file or directory
```
