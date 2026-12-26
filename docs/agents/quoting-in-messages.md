# Quoting in Messages

Quoting marks literal values embedded in message text: paths, command names, option tokens, environment variable values, and other exact strings. Apply these rules only to text that nix-moat writes: error messages, **State messages**, and **moat server** operational logs. Preserve diagnostics from third-party programs and dependencies included as a cause or captured stderr verbatim, including their quotes and backticks.

## Rules

- Wrap literal values in single quotes by default: `'<value>'`.
- Wrap a literal value in double quotes when it contains a single quote: `"<value>"`.
- Leave action phrases, environment variable names, and conceptual nouns unquoted.
- Treat quotes as visual delimiters, not shell syntax. Do not escape a value's contents for a shell.
- Do not use backticks in message text.

## Examples

```text
tool: cannot read file '/path/to/input': Permission denied
tool: cannot run 'runner': No such file or directory
tool: invalid name "name's-value"
```
