# State Messages

A **State message** is a single-line phase notification written to stderr while a program runs. It reports the phase a program is entering and is neither a result nor an error. Write machine-readable results to stdout; never write **State messages** to stdout. A successful run may write **State messages** to stderr, and **State messages** alone are not a failure.

## Format

Write exactly one line to stderr:

```text
<tool>: <present-participle phrase>
```

- Write `<tool>` as the invoked program name.
- Write `<tool>:` at the start of the line, followed by one space.
- Begin `<present-participle phrase>` with a lowercase present participle naming the phase the program itself is entering.
- End the line after `<present-participle phrase>`. Do not add a trailing period, ellipsis, or extra `key: value` section.
- Write one valid UTF-8 line with no control characters such as ESC or ANSI sequences.
- Omit color and decoration.

## Emission

Write one **State message** immediately before entering a phase that can block noticeably or change durable state.

- Announce the phase that is actually happening. Determine a **moat devshell cache** miss before announcing generation.
- The **moat launcher** sends `generating moat devshell cache` once after determining a **moat devshell cache** miss and before creating the **evaluation snapshot**. A cache hit stays silent.
- Stay silent for parsing, validation, inspection, quick checks, and no-ops.
- Do not write a completion or success message when a phase ends. The next **State message**, an error message, or the program's exit ends the phase.
- Announce a retry or polling loop once, before entering it, not on every iteration.
- Omit periodic updates, spinners, elapsed times, percentages, and expected durations.
- Do not check for a terminal before printing. Emit the same **State messages** when stderr is redirected, captured by CI, or written to a container log.
- Do not retract a preceding **State message** after a failure and do not write a `failed` state. After a failure, write only the required error message. **State messages** do not change the exit status.

### Scope and delivery

- Write **State messages** from `moat-ctl` and the **moat launcher**.
- Write `moat-ctl` **State messages** to the **host devshell**'s stderr.
- Relay each **State message** that `moat-ctl` receives from the **moat launcher** over the **startup handshake socket** to the **host devshell**'s stderr with the `moat-launcher:` prefix.
- Send the **moat launcher**'s **State message** over the **startup handshake socket** instead of writing it to the **moat launcher**'s stderr. Keep the **moat container**'s stderr owned by the **moat server**, and keep **moat launcher** error messages in the **moat container** logs.
- Treat delivery as best-effort. A missing listener or a failed connect or write must not fail the **moat launcher** or prevent the **moat server** from starting.

## Content and Values

- Name only the phase the sending program itself is entering. Do not announce another process's work or the phase's outcome.
- Use established nix-moat terms for domain objects: **moat container**, **moat server**, **moat devshell cache**, **evaluation snapshot**, **host devshell**, and **startup handshake socket**.
- Include the object of the phase when it identifies what the program is doing, such as the **moat container** name.

## Examples

```text
moat-ctl: creating moat container 'example'
moat-ctl: stopping moat container 'example'
moat-ctl: removing moat container 'example'
moat-ctl: waiting for moat server
moat-launcher: generating moat devshell cache
```
