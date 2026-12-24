# Error Messages

User-facing failures written to stderr follow:

```text
<tool>: <summary>: <cause>
<tool>: hint: <remedy>
```

`<tool>` is the invoked program name, such as `moat`.

- Write the summary as a lowercase phrase naming the failing operation and its object: path, command, socket, or environment variable. Use `cannot <action> <object>` or `invalid <object>` as appropriate.
- Append the underlying cause once. Do not chain repeated `failed to` phrases.
- Add a `hint:` line only when there is a concrete remedy.
- Omit the trailing period.
- Quote literal values per [quoting-in-messages.md](quoting-in-messages.md).
- Write errors to stderr and keep stdout for data. Exit 1 for runtime failure and 2 for usage errors.
- Format the prefix, hint, and any future color only at the CLI boundary. Keep internal errors plain.
- Omit color, decoration, and stack traces. `moat-server` operational logs are not user-facing diagnostics.

For example:

```text
moat: cannot connect to socket '/run/user/1000/nix-moat/moat.sock': No such file or directory
moat: hint: start the moat devshell to launch the server
```
