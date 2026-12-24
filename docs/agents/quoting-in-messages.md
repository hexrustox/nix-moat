# Quotes in Messages

Quote literal values interpolated into an error message: paths, command names, option tokens, environment variable values, and other exact user-facing strings.

- Use single quotes by default: `'src/foo.rs'`, `'podman'`, `'--name=foo'`.
- Use double quotes when the value contains a single quote: `"it's here"`.
- Leave action phrases, environment variable names, and conceptual nouns unquoted.
- Treat the quotes as visual delimiters, not shell escaping; do not escape their contents for a shell.
- Use no backticks in message text: they are Markdown formatting and shell command substitution, not diagnostic punctuation.

For example:

```text
moat: cannot read watch file 'src/foo.rs': Permission denied
moat: cannot run 'podman': No such file or directory
moat: invalid watch file "it's here"
```
