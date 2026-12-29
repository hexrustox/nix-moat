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
- Exit 1 for a runtime failure and 2 for a usage error. A command that defines another exit status owns that contract.
- Format the `<tool>:` prefix, captured stderr, hint, and any future color only at the CLI boundary. Keep internal errors plain.
- Error messages and **moat server** operational logs are distinct; follow `log-message.md` for operational logs.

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

- Build user-facing failures through `Failure::cannot` and `Failure::invalid`, which produce the only approved summary shapes.
- Attach a cause with `Failure::cause`. For a failed external command, attach the cause and captured stderr together with `Failure::command_failure`. Use plain detail for non-I/O causes and a command failure for an external command's exit status or signal.
- Attach remedy text with `Failure::hint`, captured stderr with `Failure::stderr`, and the usage exit kind with `Failure::usage`.
- For a spawn failure, keep the structured error format and combine the operation summary with the operating-system error as the cause.
- Map the failure's exit kind to status 1 or 2. Use an explicit exit-code override only where the command's contract requires it.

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
