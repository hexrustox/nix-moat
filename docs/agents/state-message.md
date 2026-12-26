# State Messages

A **State message** tells the user which phase a program is entering while it runs. It is neither a result nor an error. Machine-readable results belong on stdout, and failures follow [error-message.md](error-message.md).

## Format

Write one line to stderr:

```text
<tool>: <present-participle phrase>
```

- `<tool>` is the invoked program name, such as `moat-ctl` or `moat-launcher`.
- Write the phrase in lowercase with a present participle naming the phase the program itself is entering, such as `creating moat container 'nix-moat-app-0123456789ab'`, `waiting for moat server`, or `generating moat devshell cache`.
- Use **glossary** nouns and quote literal values per [quoting-in-messages.md](quoting-in-messages.md).
- End the line after the phrase: no trailing period, ellipsis, or extra `key: value` section.
- Omit color and decoration, and never include control characters such as ESC or ANSI sequences.

Never write **State messages** to stdout. Stdout is reserved for data; `moat-ctl` stdout is evaluated as shell assignments by the **host devshell**.

A successful run may write **State messages** to stderr. **State messages** alone are not a failure.

## When to Print

Print one **State message** immediately before entering a phase that can block noticeably or changes durable state. The phase must be the one actually happening; determine that a cache miss requires generation before announcing generation. The **moat launcher** sends `generating moat devshell cache` once after determining a **moat devshell cache** miss and before creating the **evaluation snapshot**; a cache hit stays silent.

Stay silent for parsing, validation, inspection, quick checks, and no-ops. Do not print a completion or success message when a phase ends. The next **State message**, a diagnostic, or the program's exit ends a phase.

Keep one line per phase:

- Announce a retry or polling loop once, before entering it, not on every iteration.
- Omit periodic updates, spinners, elapsed times, percentages, and expected durations.
- Do not check for a terminal before printing. Emit the same messages when stderr is redirected, captured by CI, or written to a container log.

A failure does not retract the preceding **State message** and does not produce a `failed` state. Print only the diagnostic required by [error-message.md](error-message.md) after it. **State messages** do not change exit status.

## Scope

This convention covers **State message** output from `moat-ctl` and `moat-launcher`. `moat-ctl` writes its own **State messages** to the **host devshell**'s stderr and relays each **State message** from the **moat launcher** received over the **startup handshake socket** to the **host devshell**'s stderr with the `moat-launcher:` prefix. The **moat launcher** sends its **State message** over that socket instead of writing it to its own stderr, so the **moat container**'s stderr remains owned by the **moat server** and launcher failure diagnostics on stderr stay in container logs. Delivery is best-effort: a missing listener or failed connect or write never fails the launcher or prevents the **moat server** from starting.

For example:

```text
moat-ctl: creating moat container 'nix-moat-app-0123456789ab'
moat-ctl: waiting for moat server
moat-launcher: generating moat devshell cache
```
